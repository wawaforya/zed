//! FileDiffView provides a UI for displaying differences between two buffers.

use anyhow::Result;
use buffer_diff::BufferDiff;
use editor::{
    DiffStyleControls, Editor, EditorEvent, EditorSettings, HiddenUnstagedDiffHunkRenderer,
    MultiBuffer, SplittableEditor,
};
use futures::{FutureExt, select_biased};
use gpui::{
    App, AppContext as _, AsyncApp, Context, Empty, Entity, EventEmitter, FocusHandle, Focusable,
    Font, IntoElement, Render, Task, WeakEntity, Window,
};
use language::{Buffer, HighlightedText, Point};
use project::{Project, ProjectPath};
use settings::Settings;
use std::{
    any::{Any, TypeId},
    path::PathBuf,
    pin::pin,
    sync::Arc,
    time::Duration,
};
use ui::{Color, ContextMenuEntry, Icon, IconName, SharedString, prelude::*};
use util::paths::PathExt as _;
use workspace::{
    Item, ItemHandle, ItemNavHistory, ToolbarItemEvent, ToolbarItemLocation, ToolbarItemView,
    Workspace,
    item::{ItemEvent, SaveOptions},
    notifications::NotifyTaskExt as _,
    searchable::SearchableItemHandle,
};

#[derive(Clone)]
pub enum ClipboardDiffTarget {
    File(ProjectPath),
    Buffer(Entity<Buffer>),
}

#[derive(Clone, Copy, PartialEq)]
enum ClipboardDirection {
    ClipboardToFile,
    FileToClipboard,
}

pub struct FileDiffView {
    editor: Entity<SplittableEditor>,
    clipboard_direction: Option<ClipboardDirection>,
    old_buffer: Entity<Buffer>,
    new_buffer: Entity<Buffer>,
    buffer_changes_tx: watch::Sender<()>,
    _recalculate_diff_task: Task<Result<()>>,
}

const RECALCULATE_DIFF_DEBOUNCE: Duration = Duration::from_millis(250);

impl FileDiffView {
    pub fn clipboard_diff_entries(
        target: ClipboardDiffTarget,
        workspace: WeakEntity<Workspace>,
        cx: &App,
    ) -> [ContextMenuEntry; 2] {
        fn clipboard_text(item: &gpui::ClipboardItem) -> Option<&str> {
            item.entries().iter().find_map(|entry| match entry {
                gpui::ClipboardEntry::String(text) => Some(text.text().as_str()),
                _ => None,
            })
        }
        let has_text = cx
            .read_from_clipboard()
            .as_ref()
            .and_then(clipboard_text)
            .is_some();
        [
            ("Diff Clipboard → File", ClipboardDirection::ClipboardToFile),
            ("Diff File → Clipboard", ClipboardDirection::FileToClipboard),
        ]
        .map(|(label, direction)| {
            let workspace = workspace.clone();
            let target = target.clone();
            ContextMenuEntry::new(label)
                .disabled(!has_text)
                .handler(move |window, cx| {
                    let item = cx.read_from_clipboard();
                    let Some(text) = item.as_ref().and_then(clipboard_text) else {
                        return;
                    };
                    Self::open_clipboard(
                        target.clone(),
                        text.to_owned(),
                        direction,
                        workspace.clone(),
                        window,
                        cx,
                    )
                    .detach_and_notify_err(workspace.clone(), window, cx);
                })
        })
    }

    fn open_clipboard(
        target: ClipboardDiffTarget,
        text: String,
        direction: ClipboardDirection,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Entity<Self>>> {
        window.spawn(cx, async move |cx| {
            let project = workspace.read_with(cx, |workspace, _| workspace.project().clone())?;
            let file = match target {
                ClipboardDiffTarget::Buffer(buffer) => buffer,
                ClipboardDiffTarget::File(path) => {
                    project
                        .update(cx, |project, cx| project.open_buffer(path, cx))
                        .await?
                }
            };
            let clipboard = cx.new(|cx| {
                let mut buffer = Buffer::local(text, cx);
                if let Some(registry) = file.read(cx).language_registry() {
                    buffer.set_language_registry(registry);
                }
                buffer.set_language(file.read(cx).language().cloned(), cx);
                buffer.set_capability(language::Capability::ReadOnly, cx);
                buffer
            });
            let version = file.read_with(cx, |buffer, _| buffer.version());
            let (base, target) = match direction {
                ClipboardDirection::ClipboardToFile => (clipboard, file.clone()),
                ClipboardDirection::FileToClipboard => (file.clone(), clipboard),
            };
            let diff = build_buffer_diff(&base, &target, cx).await?;
            workspace.update_in(cx, |workspace, window, cx| {
                let handle = cx.entity();
                let view = cx.new(|cx| {
                    let mut view = Self::new(base, target, diff, project, handle, window, cx);
                    view.clipboard_direction = Some(direction);
                    let path = view.tab_tooltip_text(cx).unwrap_or_default();
                    view.editor
                        .read(cx)
                        .rhs_editor()
                        .clone()
                        .update(cx, |editor, _| {
                            editor.set_breadcrumb_header(path.to_string());
                            if direction == ClipboardDirection::FileToClipboard {
                                editor.set_read_only(true);
                            }
                        });
                    if direction == ClipboardDirection::ClipboardToFile {
                        cx.subscribe(&view.editor, |_, _, event: &EditorEvent, cx| {
                            cx.emit(event.clone());
                        })
                        .detach();
                    }
                    if file.read(cx).version() != version {
                        view.buffer_changes_tx.send(()).ok();
                    }
                    view
                });
                workspace.active_pane().update(cx, |pane, cx| {
                    pane.add_item(Box::new(view.clone()), true, true, None, window, cx);
                });
                view
            })
        })
    }

    fn comparison_title(&self, label: impl Fn(&Entity<Buffer>) -> String) -> SharedString {
        match self.clipboard_direction {
            Some(ClipboardDirection::ClipboardToFile) => {
                format!("Clipboard → {}", label(&self.new_buffer))
            }
            Some(ClipboardDirection::FileToClipboard) => {
                format!("{} → Clipboard", label(&self.old_buffer))
            }
            None => format!("{} ↔ {}", label(&self.old_buffer), label(&self.new_buffer)),
        }
        .into()
    }

    #[ztracing::instrument(skip_all)]
    pub fn open(
        old_path: PathBuf,
        new_path: PathBuf,
        target_position: Option<Point>,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Entity<Self>>> {
        window.spawn(cx, async move |cx| {
            let project = workspace.update(cx, |workspace, _| workspace.project().clone())?;
            let old_buffer = project
                .update(cx, |project, cx| project.open_local_buffer(&old_path, cx))
                .await?;
            let new_buffer = project
                .update(cx, |project, cx| project.open_local_buffer(&new_path, cx))
                .await?;

            let buffer_diff = build_buffer_diff(&old_buffer, &new_buffer, cx).await?;

            workspace.update_in(cx, |workspace, window, cx| {
                let workspace_entity = cx.entity();
                let diff_view = cx.new(|cx| {
                    FileDiffView::new(
                        old_buffer,
                        new_buffer,
                        buffer_diff,
                        project.clone(),
                        workspace_entity,
                        window,
                        cx,
                    )
                });

                let pane = workspace.active_pane();
                pane.update(cx, |pane, cx| {
                    pane.add_item(Box::new(diff_view.clone()), true, true, None, window, cx);
                });

                if let Some(target_position) = target_position {
                    let (new_buffer, rhs_editor) = {
                        let diff_view = diff_view.read(cx);
                        (
                            diff_view.new_buffer.clone(),
                            diff_view.editor.read(cx).rhs_editor().clone(),
                        )
                    };
                    let point = new_buffer
                        .read(cx)
                        .snapshot()
                        .point_from_external_input(target_position.row, target_position.column);
                    rhs_editor.update(cx, |editor, cx| {
                        editor.go_to_singleton_buffer_point(point, window, cx);
                    });
                }

                diff_view
            })
        })
    }

    pub fn new(
        old_buffer: Entity<Buffer>,
        new_buffer: Entity<Buffer>,
        diff: Entity<BufferDiff>,
        project: Entity<Project>,
        workspace: Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let multibuffer = cx.new(|cx| {
            let mut multibuffer = MultiBuffer::singleton(new_buffer.clone(), cx);
            multibuffer.add_diff(diff.clone(), cx);
            multibuffer
        });
        let editor = cx.new(|cx| {
            let splittable = SplittableEditor::new(
                EditorSettings::get_global(cx).diff_view_style,
                multibuffer.clone(),
                project.clone(),
                workspace,
                window,
                cx,
            );
            splittable.set_diff_hunk_renderer(Some(Arc::new(HiddenUnstagedDiffHunkRenderer)), cx);
            splittable
        });

        let include_root = project.read(cx).visible_worktrees(cx).count() > 1;
        let breadcrumb_path = |buffer: &Entity<Buffer>| {
            buffer
                .read(cx)
                .snapshot()
                .resolve_file_path(include_root, cx)
                .unwrap_or_else(|| MultiBuffer::DEFAULT_TITLE.to_string())
        };
        let old_path = breadcrumb_path(&old_buffer);
        let new_path = breadcrumb_path(&new_buffer);
        editor.update(cx, |editor, cx| {
            editor.rhs_editor().update(cx, |editor, _| {
                editor.set_breadcrumb_header(format!("{old_path} ↔ {new_path}"));
            });
        });

        let (buffer_changes_tx, mut buffer_changes_rx) = watch::channel(());

        // The buffers' languages may load after the diff was built, e.g. when
        // opening the view on startup via `zed --diff`. Propagate them to the
        // base text buffer, which the split view's left-hand side displays.
        cx.subscribe(&new_buffer, {
            let base_text_buffer = diff.read(cx).base_text_buffer().downgrade();
            move |_, buffer, event, cx| {
                if let language::BufferEvent::LanguageChanged(_) = event {
                    let language = buffer.read(cx).language().cloned();
                    base_text_buffer
                        .update(cx, |base_text_buffer, cx| {
                            base_text_buffer.set_language_async(language, cx);
                        })
                        .ok();
                }
            }
        })
        .detach();

        for buffer in [&old_buffer, &new_buffer] {
            cx.subscribe(buffer, move |this, _, event, _| match event {
                language::BufferEvent::Edited { .. }
                | language::BufferEvent::LanguageChanged(_)
                | language::BufferEvent::Reparsed => {
                    this.buffer_changes_tx.send(()).ok();
                }
                _ => {}
            })
            .detach();
        }

        Self {
            editor,
            clipboard_direction: None,
            buffer_changes_tx,
            old_buffer,
            new_buffer,
            _recalculate_diff_task: cx.spawn(async move |this, cx| {
                while buffer_changes_rx.recv().await.is_ok() {
                    loop {
                        let mut timer = cx
                            .background_executor()
                            .timer(RECALCULATE_DIFF_DEBOUNCE)
                            .fuse();
                        let mut recv = pin!(buffer_changes_rx.recv().fuse());
                        select_biased! {
                            _ = timer => break,
                            _ = recv => continue,
                        }
                    }

                    log::trace!("start recalculating");
                    let (old_snapshot, new_snapshot) = this.update(cx, |this, cx| {
                        (
                            this.old_buffer.read(cx).snapshot(),
                            this.new_buffer.read(cx).snapshot(),
                        )
                    })?;
                    diff.update(cx, |diff, cx| {
                        diff.set_base_text(
                            Some(old_snapshot.text().as_str().into()),
                            new_snapshot.text.clone(),
                            cx,
                        )
                    })
                    .await;
                    log::trace!("finish recalculating");
                }
                Ok(())
            }),
        }
    }
}

#[ztracing::instrument(skip_all)]
pub async fn build_buffer_diff(
    old_buffer: &Entity<Buffer>,
    new_buffer: &Entity<Buffer>,
    cx: &mut AsyncApp,
) -> Result<Entity<BufferDiff>> {
    let old_buffer_snapshot = old_buffer.read_with(cx, |buffer, _| buffer.snapshot());
    let new_buffer_snapshot = new_buffer.read_with(cx, |buffer, _| buffer.snapshot());
    let language_registry = new_buffer.read_with(cx, |buffer, _| buffer.language_registry());

    let diff = cx.new(|cx| {
        let mut diff = BufferDiff::new(
            &new_buffer_snapshot.text,
            new_buffer_snapshot.language().cloned(),
            language_registry,
            cx,
        );
        diff.set_operations(Arc::new(buffer_diff::RestoreDiffOperations));
        diff
    });

    diff.update(cx, |diff, cx| {
        diff.set_base_text(
            Some(old_buffer_snapshot.text().into()),
            new_buffer_snapshot.text.clone(),
            cx,
        )
    })
    .await;

    Ok(diff)
}

impl EventEmitter<EditorEvent> for FileDiffView {}

impl Focusable for FileDiffView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl Item for FileDiffView {
    type Event = EditorEvent;

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Diff).color(Color::Muted))
    }

    fn tab_content_text(&self, _detail: usize, cx: &App) -> SharedString {
        let title_text = |buffer: &Entity<Buffer>| {
            buffer
                .read(cx)
                .file()
                .and_then(|file| {
                    Some(
                        file.full_path(cx)
                            .file_name()?
                            .to_string_lossy()
                            .to_string(),
                    )
                })
                .unwrap_or_else(|| MultiBuffer::DEFAULT_TITLE.into())
        };
        self.comparison_title(title_text)
    }

    fn tab_tooltip_text(&self, cx: &App) -> Option<ui::SharedString> {
        let path = |buffer: &Entity<Buffer>| {
            buffer
                .read(cx)
                .file()
                .map(|file| file.full_path(cx).compact().to_string_lossy().into_owned())
                .unwrap_or_else(|| MultiBuffer::DEFAULT_TITLE.into())
        };
        Some(self.comparison_title(path))
    }

    fn to_item_events(event: &EditorEvent, f: &mut dyn FnMut(ItemEvent)) {
        Editor::to_item_events(event, f)
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        Some("Diff View Opened")
    }

    fn deactivated(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.deactivated(window, cx);
    }

    fn act_as_type<'a>(
        &'a self,
        type_id: TypeId,
        self_handle: &'a Entity<Self>,
        cx: &'a App,
    ) -> Option<gpui::AnyEntity> {
        if type_id == TypeId::of::<Self>() {
            Some(self_handle.clone().into())
        } else {
            self.editor.act_as_type(type_id, cx)
        }
    }

    fn as_searchable(&self, _: &Entity<Self>, _: &App) -> Option<Box<dyn SearchableItemHandle>> {
        Some(Box::new(self.editor.clone()))
    }

    fn for_each_project_item(
        &self,
        cx: &App,
        f: &mut dyn FnMut(gpui::EntityId, &dyn project::ProjectItem),
    ) {
        self.editor.for_each_project_item(cx, f)
    }

    fn active_project_path(&self, cx: &App) -> Option<ProjectPath> {
        self.editor.read(cx).active_project_path(cx)
    }

    fn set_nav_history(
        &mut self,
        nav_history: ItemNavHistory,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, cx| {
            editor.rhs_editor().update(cx, |editor, _| {
                editor.set_nav_history(Some(nav_history));
            })
        });
    }

    fn navigate(
        &mut self,
        data: Arc<dyn Any + Send>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.editor.update(cx, |editor, cx| {
            editor
                .rhs_editor()
                .update(cx, |editor, cx| editor.navigate(data, window, cx))
        })
    }

    fn breadcrumb_location(&self, _: &App) -> ToolbarItemLocation {
        ToolbarItemLocation::PrimaryLeft
    }

    fn breadcrumbs(&self, cx: &App) -> Option<(Vec<HighlightedText>, Option<Font>)> {
        self.editor.breadcrumbs(cx)
    }

    fn added_to_workspace(
        &mut self,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, cx| {
            editor.rhs_editor().update(cx, |editor, cx| {
                editor.added_to_workspace(workspace, window, cx)
            })
        });
    }

    fn is_dirty(&self, cx: &App) -> bool {
        self.clipboard_direction == Some(ClipboardDirection::ClipboardToFile)
            && self.editor.read(cx).is_dirty(cx)
    }

    fn has_conflict(&self, cx: &App) -> bool {
        self.clipboard_direction == Some(ClipboardDirection::ClipboardToFile)
            && self.editor.read(cx).has_conflict(cx)
    }

    fn has_deleted_file(&self, cx: &App) -> bool {
        self.clipboard_direction == Some(ClipboardDirection::ClipboardToFile)
            && self.editor.read(cx).has_deleted_file(cx)
    }

    fn can_save(&self, cx: &App) -> bool {
        self.editor.read(cx).rhs_editor().read(cx).can_save(cx)
    }

    fn can_save_as(&self, cx: &App) -> bool {
        self.clipboard_direction == Some(ClipboardDirection::ClipboardToFile)
            && self.new_buffer.read(cx).capability().editable()
    }

    fn save_as(
        &mut self,
        project: Entity<Project>,
        path: ProjectPath,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.editor
            .update(cx, |editor, cx| editor.save_as(project, path, window, cx))
    }

    fn save(
        &mut self,
        options: SaveOptions,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.editor.save(options, project, window, cx)
    }
}

impl Render for FileDiffView {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        self.editor.clone()
    }
}

pub struct FileDiffStyleToolbar {
    file_diff: Option<WeakEntity<FileDiffView>>,
}

impl FileDiffStyleToolbar {
    pub fn new(_: &mut Context<Self>) -> Self {
        Self { file_diff: None }
    }

    fn file_diff(&self) -> Option<Entity<FileDiffView>> {
        self.file_diff.as_ref()?.upgrade()
    }
}

impl EventEmitter<ToolbarItemEvent> for FileDiffStyleToolbar {}

impl ToolbarItemView for FileDiffStyleToolbar {
    fn set_active_pane_item(
        &mut self,
        active_pane_item: Option<&dyn ItemHandle>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> ToolbarItemLocation {
        self.file_diff = active_pane_item
            .and_then(|item| item.act_as::<FileDiffView>(cx))
            .map(|entity| entity.downgrade());

        if self.file_diff.is_some() {
            ToolbarItemLocation::PrimaryLeft
        } else {
            ToolbarItemLocation::Hidden
        }
    }
}

impl Render for FileDiffStyleToolbar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(file_diff) = self.file_diff() else {
            return Empty.into_any_element();
        };

        let editor = file_diff.read(cx).editor.clone();

        h_flex()
            .pl_0p5()
            .gap_1()
            .child(DiffStyleControls::new(editor))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use editor::test::editor_test_context::assert_state_with_diff;
    use gpui::BorrowAppContext;
    use gpui::TestAppContext;
    use language::{Language, LanguageConfig};
    use project::{FakeFs, Fs, Project};
    use settings::{DiffViewStyle, SettingsStore};
    use std::path::PathBuf;
    use unindent::unindent;
    use util::path;
    use workspace::MultiWorkspace;

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.editor.diff_view_style = Some(DiffViewStyle::Unified);
                });
            });
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });
    }

    #[gpui::test]
    async fn test_diff_view(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/test"),
            serde_json::json!({
                "old_file.txt": "old line 1\nline 2\nold line 3\nline 4\n",
                "new_file.txt": "new line 1\nline 2\nnew line 3\nline 4\n"
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/test").as_ref()], cx).await;

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let diff_view = workspace
            .update_in(cx, |workspace, window, cx| {
                FileDiffView::open(
                    path!("/test/old_file.txt").into(),
                    path!("/test/new_file.txt").into(),
                    None,
                    workspace.weak_handle(),
                    window,
                    cx,
                )
            })
            .await
            .unwrap();

        // Verify initial diff
        assert_state_with_diff(
            &diff_view.read_with(cx, |diff_view, cx| {
                diff_view.editor.read(cx).rhs_editor().clone()
            }),
            cx,
            &unindent(
                "
                - old line 1
                + ˇnew line 1
                  line 2
                - old line 3
                + new line 3
                  line 4
                ",
            ),
        );

        // Modify the new file on disk
        fs.save(
            path!("/test/new_file.txt").as_ref(),
            &unindent(
                "
                new line 1
                line 2
                new line 3
                line 4
                new line 5
                ",
            )
            .into(),
            Default::default(),
        )
        .await
        .unwrap();

        // The diff now reflects the changes to the new file
        cx.executor().advance_clock(RECALCULATE_DIFF_DEBOUNCE);
        assert_state_with_diff(
            &diff_view.read_with(cx, |diff_view, cx| {
                diff_view.editor.read(cx).rhs_editor().clone()
            }),
            cx,
            &unindent(
                "
                - old line 1
                + ˇnew line 1
                  line 2
                - old line 3
                + new line 3
                  line 4
                + new line 5
                ",
            ),
        );

        // Modify the old file on disk
        fs.save(
            path!("/test/old_file.txt").as_ref(),
            &unindent(
                "
                new line 1
                line 2
                old line 3
                line 4
                ",
            )
            .into(),
            Default::default(),
        )
        .await
        .unwrap();

        // The diff now reflects the changes to the new file
        cx.executor().advance_clock(RECALCULATE_DIFF_DEBOUNCE);
        assert_state_with_diff(
            &diff_view.read_with(cx, |diff_view, cx| {
                diff_view.editor.read(cx).rhs_editor().clone()
            }),
            cx,
            &unindent(
                "
                  ˇnew line 1
                  line 2
                - old line 3
                + new line 3
                  line 4
                + new line 5
                ",
            ),
        );

        diff_view.read_with(cx, |diff_view, cx| {
            assert_eq!(
                diff_view.tab_content_text(0, cx),
                "old_file.txt ↔ new_file.txt"
            );
            assert_eq!(
                diff_view.tab_tooltip_text(cx).unwrap(),
                format!(
                    "{} ↔ {}",
                    path!("test/old_file.txt"),
                    path!("test/new_file.txt")
                )
            );
            let (breadcrumbs, _) = diff_view.breadcrumbs(cx).unwrap();
            assert_eq!(
                breadcrumbs
                    .iter()
                    .map(|crumb| crumb.text.as_ref())
                    .collect::<Vec<_>>(),
                vec!["old_file.txt ↔ new_file.txt"]
            );
        });

        let toolbar = cx.new(FileDiffStyleToolbar::new);
        let location = toolbar.update_in(cx, |toolbar, window, cx| {
            toolbar.set_active_pane_item(Some(&diff_view), window, cx)
        });
        assert_eq!(location, ToolbarItemLocation::PrimaryLeft);
        assert_eq!(
            toolbar.read_with(cx, |toolbar, _| toolbar.file_diff()),
            Some(diff_view.clone())
        );

        let location = toolbar.update_in(cx, |toolbar, window, cx| {
            toolbar.set_active_pane_item(None, window, cx)
        });
        assert_eq!(location, ToolbarItemLocation::Hidden);
        assert_eq!(
            toolbar.read_with(cx, |toolbar, _| toolbar.file_diff()),
            None
        );
    }

    #[gpui::test]
    async fn test_split_diff_view_highlights_base_text_after_language_load(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.editor.diff_view_style = Some(DiffViewStyle::Split);
                });
            });
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/test"),
            serde_json::json!({
                "old_file.rs": "fn main() {}\n",
                "new_file.rs": "fn main() { unimplemented!() }\n",
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/test").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let diff_view = workspace
            .update_in(cx, |workspace, window, cx| {
                FileDiffView::open(
                    path!("/test/old_file.rs").into(),
                    path!("/test/new_file.rs").into(),
                    None,
                    workspace.weak_handle(),
                    window,
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();

        // Language detection completes only after the diff view was created,
        // as happens on startup with `zed -n --diff old new`.
        let language = Arc::new(Language::new(
            LanguageConfig {
                name: "Rust".into(),
                ..LanguageConfig::default()
            },
            None,
        ));
        diff_view.update(cx, |diff_view, cx| {
            diff_view.new_buffer.update(cx, |buffer, cx| {
                buffer.set_language(Some(language.clone()), cx);
            });
        });
        cx.run_until_parked();

        let lhs_language = diff_view.read_with(cx, |diff_view, cx| {
            let lhs_editor = diff_view
                .editor
                .read(cx)
                .lhs_editor()
                .expect("diff view should be split")
                .clone();
            let buffer = lhs_editor
                .read(cx)
                .buffer()
                .read(cx)
                .all_buffers()
                .into_iter()
                .next()
                .expect("lhs multibuffer should have a buffer");
            buffer.read(cx).language().map(|language| language.name())
        });
        assert_eq!(lhs_language, Some("Rust".into()));
    }

    #[gpui::test]
    async fn test_clipboard_file_diff_directions_and_save(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/test"), serde_json::json!({"file.txt": "on disk"}))
            .await;
        let project = Project::test(fs.clone(), [path!("/test").as_ref()], cx).await;
        let (root, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        cx.run_until_parked();
        let workspace = root.read_with(cx, |root, _| root.workspace().clone());
        let path = project.read_with(cx, |project, cx| {
            project
                .find_project_path(path!("/test/file.txt"), cx)
                .expect("file")
        });
        let open = |target, direction, cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                FileDiffView::open_clipboard(
                    target,
                    "pasted".into(),
                    direction,
                    workspace.downgrade(),
                    window,
                    cx,
                )
            })
        };
        let forward = open(
            ClipboardDiffTarget::File(path),
            ClipboardDirection::ClipboardToFile,
            cx,
        )
        .await
        .expect("clipboard to file");
        cx.run_until_parked();
        let file = forward.update_in(cx, |view, window, cx| {
            assert_eq!(view.tab_content_text(0, cx), "Clipboard → file.txt");
            assert_eq!(view.old_buffer.read(cx).text(), "pasted");
            assert_eq!(view.new_buffer.read(cx).text(), "on disk");
            assert!(view.can_save(cx));
            view.editor.update(cx, |editor, cx| {
                assert!(!editor.rhs_editor().read(cx).read_only(cx));
                editor.toggle_split(&editor::ToggleSplitDiff, window, cx);
                assert!(editor.lhs_editor().expect("left").read(cx).read_only(cx));
                editor.rhs_editor().update(cx, |editor, cx| {
                    assert!(!editor.read_only(cx));
                    editor.insert("edited ", window, cx);
                });
            });
            assert!(view.is_dirty(cx));
            view.new_buffer.clone()
        });
        assert_eq!(
            file.read_with(cx, |buffer, _| buffer.text()),
            "edited on disk"
        );
        let reverse = open(
            ClipboardDiffTarget::Buffer(file.clone()),
            ClipboardDirection::FileToClipboard,
            cx,
        )
        .await
        .expect("file to clipboard");
        cx.run_until_parked();
        reverse.update_in(cx, |view, window, cx| {
            assert_eq!(view.tab_content_text(0, cx), "file.txt → Clipboard");
            assert_eq!(view.old_buffer, file);
            assert_eq!(view.new_buffer.read(cx).text(), "pasted");
            assert!(!view.can_save(cx));
            assert!(!view.can_save_as(cx));
            assert!(!view.is_dirty(cx));
            view.editor.update(cx, |editor, cx| {
                assert!(editor.rhs_editor().read(cx).read_only(cx));
                if !editor.is_split() {
                    editor.toggle_split(&editor::ToggleSplitDiff, window, cx);
                }
                assert!(editor.lhs_editor().expect("left").read(cx).read_only(cx));
                assert!(editor.rhs_editor().read(cx).read_only(cx));
            });
        });
        forward
            .update_in(cx, |view, window, cx| {
                view.save(SaveOptions::default(), project.clone(), window, cx)
            })
            .await
            .expect("save file");
        cx.run_until_parked();
        assert_eq!(
            fs.load(path!("/test/file.txt").as_ref())
                .await
                .expect("saved file")
                .replace("\r\n", "\n"),
            "edited on disk\n"
        );
        assert!(!forward.read_with(cx, |view, cx| view.is_dirty(cx)));

        let untitled = project
            .update(cx, |project, cx| project.create_buffer(None, true, cx))
            .await
            .expect("untitled");
        let empty = open(
            ClipboardDiffTarget::Buffer(untitled.clone()),
            ClipboardDirection::ClipboardToFile,
            cx,
        )
        .await
        .expect("empty target");
        empty.read_with(cx, |view, cx| {
            assert_eq!(view.new_buffer, untitled);
            assert!(view.can_save_as(cx));
            assert!(!view.can_save(cx));
            assert!(!view.editor.read(cx).rhs_editor().read(cx).read_only(cx));
        });
        file.update(cx, |buffer, cx| {
            buffer.set_capability(language::Capability::Read, cx)
        });
        let read_only = open(
            ClipboardDiffTarget::Buffer(file),
            ClipboardDirection::ClipboardToFile,
            cx,
        )
        .await
        .expect("read-only target");
        read_only.read_with(cx, |view, cx| {
            assert!(!view.can_save(cx));
            assert!(!view.can_save_as(cx));
            assert!(view.editor.read(cx).rhs_editor().read(cx).read_only(cx));
        });
    }

    #[gpui::test]
    async fn test_save_changes_in_diff_view(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/test"),
            serde_json::json!({
                "old_file.txt": "old line 1\nline 2\nold line 3\nline 4\n",
                "new_file.txt": "new line 1\nline 2\nnew line 3\nline 4\n"
            }),
        )
        .await;

        let project = Project::test(fs.clone(), ["/test".as_ref()], cx).await;

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let diff_view = workspace
            .update_in(cx, |workspace, window, cx| {
                FileDiffView::open(
                    PathBuf::from(path!("/test/old_file.txt")),
                    PathBuf::from(path!("/test/new_file.txt")),
                    None,
                    workspace.weak_handle(),
                    window,
                    cx,
                )
            })
            .await
            .unwrap();

        diff_view.update_in(cx, |diff_view, window, cx| {
            diff_view.editor.update(cx, |splittable, cx| {
                splittable.rhs_editor().update(cx, |editor, cx| {
                    editor.insert("modified ", window, cx);
                });
            });
        });

        diff_view.update_in(cx, |diff_view, _, cx| {
            let buffer = diff_view.new_buffer.read(cx);
            assert!(buffer.is_dirty(), "Buffer should be dirty after edits");
        });

        let save_task = diff_view.update_in(cx, |diff_view, window, cx| {
            workspace::Item::save(
                diff_view,
                workspace::item::SaveOptions::default(),
                project.clone(),
                window,
                cx,
            )
        });

        save_task.await.expect("Save should succeed");

        let saved_content = fs.load(path!("/test/new_file.txt").as_ref()).await.unwrap();
        assert_eq!(
            saved_content,
            "modified new line 1\nline 2\nnew line 3\nline 4\n"
        );

        diff_view.update_in(cx, |diff_view, _, cx| {
            let buffer = diff_view.new_buffer.read(cx);
            assert!(!buffer.is_dirty(), "Buffer should not be dirty after save");
        });
    }
}
