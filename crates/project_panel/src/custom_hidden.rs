use super::{ProjectPanel, ToggleCustomHiddenFiles};
use gpui::{App, Context, Entity, Render, WeakEntity, Window};
use project::{Entry, WorktreeId, customization::HiddenRules};
use std::sync::Arc;
use ui::{ButtonCommon, Clickable, Tooltip, prelude::*};
use workspace::{HideStatusItem, ItemHandle, StatusItemView, Workspace};

pub(super) struct Visibility {
    pub rules: Arc<HiddenRules>,
    pub enabled: bool,
}

impl ProjectPanel {
    pub(super) fn refresh_custom_hidden(&mut self, id: WorktreeId, cx: &App) {
        let Some(rules) = self
            .project
            .read(cx)
            .customization(id, cx)
            .and_then(|config| config.hidden.clone())
        else {
            self.custom_hidden.remove(&id);
            if self.last_custom_worktree == Some(id) {
                self.last_custom_worktree = None;
            }
            return;
        };
        let enabled = self
            .custom_hidden
            .get(&id)
            .filter(|previous| previous.rules.enable == rules.enable)
            .map_or(rules.enable, |previous| previous.enabled);
        self.custom_hidden.insert(id, Visibility { rules, enabled });
    }

    pub(super) fn active_hidden_rules(&self, id: WorktreeId) -> Option<&Arc<HiddenRules>> {
        self.custom_hidden
            .get(&id)
            .filter(|visibility| visibility.enabled)
            .map(|visibility| &visibility.rules)
    }

    pub(super) fn custom_hidden_target(
        &self,
        workspace: &Workspace,
        window: &Window,
        cx: &App,
    ) -> Option<WorktreeId> {
        if self.custom_hidden.is_empty() {
            return None;
        }
        let project = self.project.read(cx);
        let selected = self.selection.map(|entry| entry.worktree_id);
        let id = selected
            .filter(|_| self.contains_focus(window, cx))
            .or_else(|| {
                workspace
                    .active_item(cx)?
                    .project_path(cx)
                    .map(|path| path.worktree_id)
            })
            .filter(|id| {
                project
                    .worktree_for_id(*id, cx)
                    .is_some_and(|tree| tree.read(cx).is_visible())
            })
            .or(self.last_custom_worktree)
            .or_else(|| selected.filter(|id| self.custom_hidden.contains_key(id)))
            .or_else(|| {
                project
                    .visible_worktrees(cx)
                    .map(|tree| tree.read(cx).id())
                    .find(|id| self.custom_hidden.contains_key(id))
            })?;
        self.custom_hidden.contains_key(&id).then_some(id)
    }

    pub(super) fn clear_custom_hidden_selection(&mut self, cx: &App) {
        if self.custom_hidden.is_empty() {
            return;
        }
        let project = self.project.read(cx);
        let visible = |selection: &workspace::SelectedEntry| {
            let Some(visibility) = self
                .custom_hidden
                .get(&selection.worktree_id)
                .filter(|state| state.enabled)
            else {
                return true;
            };
            project
                .worktree_for_id(selection.worktree_id, cx)
                .and_then(|tree| tree.read(cx).entry_for_id(selection.entry_id))
                .is_none_or(|entry| !visibility.rules.hides(&entry.path, entry.is_dir()))
        };
        self.selection = self.selection.filter(visible);
        self.marked_entries.retain(visible);
    }
}

pub(super) fn matches(rules: Option<&Arc<HiddenRules>>, entry: &Entry) -> bool {
    rules.is_some_and(|rules| rules.matches(&entry.path, entry.is_dir()))
}

pub struct CustomHiddenFilesButton {
    workspace: WeakEntity<Workspace>,
}

impl CustomHiddenFilesButton {
    pub fn new(workspace: &Entity<Workspace>, cx: &mut Context<Self>) -> Self {
        cx.subscribe(workspace, |_, _, event, cx| {
            if let workspace::Event::PanelAdded(view) = event
                && let Ok(panel) = view.clone().downcast::<ProjectPanel>()
            {
                cx.observe(&panel, |_, _, cx| cx.notify()).detach();
                cx.notify();
            }
        })
        .detach();
        Self {
            workspace: workspace.downgrade(),
        }
    }

    fn state(&self, window: &Window, cx: &App) -> Option<(bool, String)> {
        let workspace = self.workspace.upgrade()?;
        let workspace = workspace.read(cx);
        let panel = workspace.panel::<ProjectPanel>(cx)?;
        let panel = panel.read(cx);
        let id = panel.custom_hidden_target(workspace, window, cx)?;
        let enabled = panel.custom_hidden.get(&id)?.enabled;
        let mut title = if enabled {
            "Show Custom Hidden Files"
        } else {
            "Hide Custom Hidden Files"
        }
        .to_owned();
        let project = panel.project.read(cx);
        if project.visible_worktrees(cx).nth(1).is_some() {
            let tree = project.worktree_for_id(id, cx)?;
            title.push_str(&format!(" ({})", tree.read(cx).root_name()));
        }
        Some((enabled, title))
    }
}

impl Render for CustomHiddenFilesButton {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some((enabled, title)) = self.state(window, cx) else {
            return div().hidden();
        };
        let icon = if enabled {
            IconName::EyeOff
        } else {
            IconName::Eye
        };
        div().debug_selector(|| "custom-hidden-files".into()).child(
            IconButton::new("toggle-custom-hidden-files", icon)
                .icon_size(IconSize::Small)
                .when(!enabled, |button| button.icon_color(Color::Accent))
                .tab_index(0isize)
                .aria_label(title.clone())
                .tooltip(move |_, cx| {
                    Tooltip::for_action(title.clone(), &ToggleCustomHiddenFiles, cx)
                })
                .on_click(|_, window, cx| {
                    window.dispatch_action(Box::new(ToggleCustomHiddenFiles), cx)
                }),
        )
    }
}

impl StatusItemView for CustomHiddenFilesButton {
    fn set_active_pane_item(
        &mut self,
        _: Option<&dyn ItemHandle>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.notify();
    }

    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
        None
    }
}
