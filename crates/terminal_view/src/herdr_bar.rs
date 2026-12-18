use crate::{
    herdr_connection::{Connection, Location},
    herdr_terminal::Surface,
};
use anyhow::{Context as _, Result, ensure};
use db::kvp::KeyValueStore;
use editor::{Editor, actions::SelectAll};
use gpui::{
    App, AppContext as _, Context, Entity, Focusable, PromptLevel, Render, ScrollHandle,
    Subscription, Task, TaskExt, WeakEntity, Window, actions, div,
};
use herdr::{Change, Client, Events, Space, Tab, Target};
use project::{Project, trusted_worktrees::TrustedWorktrees};
use serde_json::{Value, json};
use settings::{Settings, SettingsContent, SettingsStore};
use std::{
    cell::RefCell,
    collections::HashMap,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};
use ui::{CommonAnimationExt, ContextMenu, Tooltip, prelude::*, right_click_menu};
use util::ResultExt;
use workspace::{
    AlternateLocation, CenterTab, Pane, Toast, Workspace, notifications::NotificationId,
};

actions!(
    herdr,
    [
        /// Enables or disables Herdr terminal sessions in all workspaces.
        Toggle,
        /// Creates a persistent terminal in the current project's Herdr Space.
        NewTerminal,
        /// Renames the active Herdr tab.
        RenameTab,
        /// Closes the active Herdr tab and ends its terminal.
        CloseTab,
        /// Shows the next terminal in a split Herdr tab.
        NextPane,
        /// Returns to the editor without terminating the session.
        ShowEditor,
    ]
);

#[derive(Clone, Copy, PartialEq, Eq, settings::RegisterSetting)]
struct HerdrSettings {
    enabled: bool,
    min_tab_width: u32,
    max_tab_width: u32,
}

impl Settings for HerdrSettings {
    fn from_settings(content: &SettingsContent) -> Self {
        let settings = content.herdr.as_ref();
        let min_tab_width = settings
            .and_then(|settings| settings.min_tab_width)
            .unwrap_or(100)
            .max(1);
        Self {
            enabled: settings
                .and_then(|settings| settings.enabled)
                .unwrap_or(true),
            min_tab_width,
            max_tab_width: settings
                .and_then(|settings| settings.max_tab_width)
                .unwrap_or(280)
                .max(min_tab_width),
        }
    }
}

struct Integration {
    settings: HerdrSettings,
    connection: Option<Entity<Connection>>,
}

impl gpui::Global for Integration {}

pub fn init(cx: &mut App) {
    cx.spawn(async |cx| {
        let executable = cx.background_spawn(async { which::which("hc").ok() }).await;
        cx.update(|cx| install(executable, cx));
    })
    .detach();
}

fn install(executable: Option<PathBuf>, cx: &mut App) {
    let Some(executable) = executable else { return };
    configure(&executable, cx);
    cx.observe_global::<SettingsStore>(move |cx| configure(&executable, cx))
        .detach();
    cx.observe_new(|workspace: &mut Workspace, window, cx| {
        if let Some(window) = window {
            install_workspace(workspace, window, cx);
        }
    })
    .detach();

    // A workspace may have opened while the background PATH lookup was in progress.
    if let Some(state) = workspace::AppState::try_global(cx) {
        let workspaces = state
            .workspace_store
            .read(cx)
            .workspaces_with_windows()
            .filter_map(|(window, workspace)| Some((window, workspace.upgrade()?)))
            .collect::<Vec<_>>();
        for (window, workspace) in workspaces {
            window
                .update(cx, |_, window, cx| {
                    workspace.update(cx, |workspace, cx| install_workspace(workspace, window, cx));
                })
                .log_err();
        }
    }
}

fn configure(executable: &Path, cx: &mut App) {
    let settings = *HerdrSettings::get_global(cx);
    let current = cx.try_global::<Integration>();
    if current.is_some_and(|current| current.settings == settings) {
        return;
    }
    let connection = current.and_then(|current| current.connection.clone());
    let connection = settings.enabled.then(|| {
        connection.unwrap_or_else(|| cx.new(|cx| Connection::start(executable.to_owned(), cx)))
    });
    cx.set_global(Integration {
        settings,
        connection,
    });
}

fn install_workspace(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    let bar = Rc::new(RefCell::new(None::<Entity<Bar>>));
    let sync = {
        let bar = Rc::downgrade(&bar);
        move |workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>| {
            let Some(bar) = bar.upgrade() else { return };
            let connection = cx.global::<Integration>().connection.clone();
            let mut slot = bar.borrow_mut();
            if let Some(connection) = connection {
                if let Some(bar) = slot.as_ref() {
                    bar.update(cx, |_, cx| cx.notify());
                } else {
                    let handle = cx.weak_entity();
                    let project = workspace.project().clone();
                    *slot = Some(cx.new(|cx| Bar::new(handle, project, connection, window, cx)));
                }
            } else if let Some(bar) = slot.take() {
                bar.update(cx, |bar, cx| bar.hide(window, cx));
                workspace.set_center_header(None, cx);
            }
            cx.notify();
        }
    };
    sync(workspace, window, cx);
    cx.observe_global_in::<Integration>(window, sync).detach();
    workspace.set_center_tab_provider({
        let bar = bar.clone();
        move |cx| {
            bar.borrow()
                .as_ref()
                .map(|bar| bar.read(cx).switcher_tabs(bar, cx))
                .unwrap_or_default()
        }
    });
    workspace.register_action(|workspace, _: &Toggle, _, cx| {
        let fs = workspace.app_state().fs.clone();
        let written = settings::update_settings_file_with_completion(fs, cx, |content, cx| {
            content.herdr.get_or_insert_default().enabled =
                Some(!HerdrSettings::get_global(cx).enabled);
        });
        cx.spawn(async move |workspace, cx| {
            if let Err(error) = written.await? {
                workspace.update(cx, |workspace, cx| {
                    workspace.show_toast(
                        Toast::new(
                            NotificationId::unique::<Toggle>(),
                            format!("Could not update Herdr settings: {error:#}"),
                        ),
                        cx,
                    );
                })?;
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    });
    workspace.register_action_renderer(move |div, _, window, _| {
        let slot = bar.borrow();
        let Some(bar) = slot.as_ref() else { return div };
        div.on_action(
            window.listener_for(bar, |bar, _: &NewTerminal, window, cx| {
                bar.edit(None, window, cx);
            }),
        )
        .on_action(window.listener_for(bar, |bar, _: &CloseTab, window, cx| {
            bar.close_active(window, cx);
        }))
        .on_action(window.listener_for(bar, |bar, _: &RenameTab, window, cx| {
            if let Some(active) = &bar.active {
                bar.rename(active.tab.clone(), window, cx);
            }
        }))
        .on_action(window.listener_for(bar, |bar, _: &NextPane, window, cx| {
            if let Some(active) = &bar.active {
                let id = active.tab.clone();
                cx.defer_in(window, move |bar, window, cx| {
                    bar.select(id, true, window, cx)
                });
            }
        }))
        .on_action(window.listener_for(bar, |bar, _: &ShowEditor, window, cx| {
            if let Some(pane) = bar.active.as_ref().and_then(|active| active.pane.upgrade())
                && pane.read(cx).active_item().is_some()
            {
                pane.update(cx, |pane, cx| {
                    pane.activate_item(pane.active_item_index(), true, true, window, cx);
                });
            } else {
                bar.hide(window, cx);
            }
        }))
    });
}

pub(super) struct Bar {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    connection: Entity<Connection>,
    location: Option<Location>,
    target: Option<Target>,
    space: Option<Space>,
    layout_version: u64,
    revision: u64,
    heartbeat: u64,
    machines: Value,
    error: Option<String>,
    active: Option<Active>,
    // Detaching the last viewer can resize the PTY to Herdr's headless grid.
    surfaces: HashMap<String, Entity<Surface>>,
    history: HashMap<String, (usize, String)>,
    pending_seen: HashMap<String, u64>,
    rename: Option<TabRename>,
    loading: Option<Task<()>>,
    editing: bool,
    pending_tab: Option<String>,
    scroll: ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

struct TabRename {
    tab: String,
    initial_title: String,
    editor: Entity<Editor>,
    _subscription: Subscription,
}

struct Session {
    target: Target,
    space: String,
    tab: String,
    address: String,
}

struct Active {
    tab: String,
    address: String,
    pane: WeakEntity<Pane>,
    surface: WeakEntity<Surface>,
    focus: gpui::FocusHandle,
    seen: Option<u64>,
    _subscription: Subscription,
}

#[derive(Clone)]
struct DragTab {
    bar: WeakEntity<Bar>,
    id: String,
    title: String,
}
impl Render for DragTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_3()
            .py_1()
            .bg(cx.theme().colors().elevated_surface_background)
            .child(Label::new(self.title.clone()))
    }
}

impl Bar {
    fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        connection: Entity<Connection>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut subscriptions = vec![
            cx.observe_in(&connection, window, |this: &mut Self, _, window, cx| {
                this.refresh(window, cx)
            }),
            cx.subscribe_in(&project, window, |this, _, event, window, cx| {
                if matches!(
                    event,
                    project::Event::WorktreeAdded(_)
                        | project::Event::WorktreeRemoved(_)
                        | project::Event::WorktreeOrderChanged
                ) {
                    this.refresh(window, cx);
                }
            }),
            cx.observe_window_activation(window, |this, window, cx| this.mark_seen(window, cx)),
        ];
        if let Some(trusted) = TrustedWorktrees::try_get_global(cx) {
            subscriptions.push(cx.subscribe_in(&trusted, window, |this, _, _, window, cx| {
                this.refresh(window, cx);
            }));
        }
        let mut bar = Self {
            workspace,
            project,
            connection,
            location: None,
            target: None,
            space: None,
            layout_version: 0,
            revision: 0,
            heartbeat: 0,
            machines: Value::Null,
            error: None,
            active: None,
            surfaces: HashMap::new(),
            history: HashMap::new(),
            pending_seen: HashMap::new(),
            rename: None,
            loading: None,
            editing: false,
            pending_tab: None,
            scroll: ScrollHandle::new(),
            _subscriptions: subscriptions,
        };
        bar.refresh(window, cx);
        bar
    }

    fn notify_error(&self, message: String, cx: &mut Context<Self>) {
        let workspace = self.workspace.clone();
        cx.defer(move |cx| {
            if let Some(workspace) = workspace.upgrade() {
                workspace.update(cx, |workspace, cx| {
                    workspace.show_toast(Toast::new(NotificationId::unique::<Bar>(), message), cx)
                });
            }
        });
    }

    fn set_space(
        &mut self,
        target: Option<Target>,
        space: Option<Space>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let visible = space.as_ref().is_some_and(|space| !space.tabs.is_empty());
        let was_visible = self
            .space
            .as_ref()
            .is_some_and(|space| !space.tabs.is_empty());
        let changed = self.target != target
            || self.space.as_ref().map(|space| &space.id) != space.as_ref().map(|space| &space.id);
        if changed {
            self.hide(window, cx);
            self.surfaces.clear();
            self.history.clear();
        } else if let Some(space) = &space {
            if let Some(active) = &self.active
                && !space
                    .tabs
                    .iter()
                    .any(|tab| tab.id == active.tab && tab.addresses.contains(&active.address))
            {
                self.hide(window, cx);
            }
            self.surfaces
                .retain(|address, _| space.tabs.iter().any(|tab| tab.addresses.contains(address)));
            self.history
                .retain(|id, _| space.tabs.iter().any(|tab| tab.id == *id));
        }
        self.target = target;
        self.space = space;
        if visible != was_visible {
            let workspace = self.workspace.clone();
            let header = visible.then(|| cx.entity().into());
            cx.defer(move |cx| {
                if let Some(workspace) = workspace.upgrade() {
                    workspace.update(cx, |workspace, cx| workspace.set_center_header(header, cx));
                }
            });
        }
    }

    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let location = if TrustedWorktrees::has_restricted_worktrees(
            &self.project.read(cx).worktree_store(),
            cx,
        ) {
            None
        } else {
            Location::for_project(&self.project, cx)
        };
        if location != self.location {
            self.location = location.clone();
            self.set_space(None, None, window, cx);
            self.pending_tab = None;
            self.rename = None;
            self.loading = None;
            self.revision = 0;
            cx.notify();
        }
        let Some(location) = location else { return };
        let connection = self.connection.read(cx);
        let Some(client) = connection.client.clone() else {
            self.error = connection.error.clone();
            self.loading = None;
            cx.notify();
            return;
        };
        let retry = self.error.is_some() && self.heartbeat != connection.heartbeat;
        self.heartbeat = connection.heartbeat;
        if self.revision == connection.revision && !retry {
            self.mark_seen(window, cx);
            if self.space.is_some() {
                cx.notify();
            }
            return;
        }
        self.revision = connection.revision;
        let machines = connection.machines.clone();
        let directories = connection
            .records
            .iter()
            .map(|(address, record)| {
                (
                    address.clone(),
                    Events::directory(record).unwrap_or_default().to_owned(),
                )
            })
            .collect();
        let store = KeyValueStore::global(cx);
        let cached = self.target.clone().filter(|_| machines == self.machines);
        self.loading = Some(cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let target = match cached {
                        Some(target) => target,
                        None => location.resolve(&machines).await?,
                    };
                    let bindings = store.scoped("herdr-space-project");
                    let (version, space) = target
                        .visible_space(&client, directories, |key| bindings.read(key))
                        .await?;
                    if let Some(space) = &space
                        && !space.tabs.is_empty()
                    {
                        let key = target.address(&space.id);
                        let path = target.project_path();
                        if let Some(bound) = bindings.read(&key)? {
                            ensure!(
                                bound == path,
                                "Herdr Space already bound to another project"
                            );
                        } else {
                            bindings.write(key, path).await?;
                        }
                    }
                    anyhow::Ok((target, version, space, machines))
                })
                .await;
            this.update_in(cx, |this, window, cx| {
                this.loading = None;
                match result {
                    Ok((target, version, space, machines)) => {
                        this.layout_version = version;
                        this.machines = machines;
                        this.error = None;
                        this.set_space(Some(target), space, window, cx);
                        if let Some(id) = this.pending_tab.take() {
                            this.select(id, false, window, cx);
                        }
                    }
                    Err(error) => this.error = Some(format!("{error:#}")),
                }
                cx.notify();
            })
            .log_err();
        }));
    }

    fn tab(&self, id: &str) -> Option<&Tab> {
        self.space.as_ref()?.tabs.iter().find(|tab| tab.id == id)
    }

    fn ready(&self, cx: &App) -> Result<(Arc<Client>, Target)> {
        ensure!(
            self.project.read(cx).supports_terminal(cx)
                && !TrustedWorktrees::has_restricted_worktrees(
                    &self.project.read(cx).worktree_store(),
                    cx
                ),
            "Herdr requires a trusted project with terminal support"
        );
        ensure!(
            self.location.is_some(),
            "Herdr requires a local or SSH project directory"
        );
        if let Some(error) = &self.error {
            anyhow::bail!("{error}");
        }
        let client = self
            .connection
            .read(cx)
            .client
            .clone()
            .context("Herdr is not connected")?;
        let target = self
            .target
            .clone()
            .context("Waiting for Herdr to load this project")?;
        ensure!(
            self.machines == self.connection.read(cx).machines,
            "Herdr machine list changed; try again"
        );
        Ok((client, target))
    }

    fn edit(&mut self, change: Option<Change>, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing {
            return;
        }
        let (client, target) = match self.ready(cx) {
            Ok(pair) => pair,
            Err(error) => {
                self.notify_error(format!("{error:#}"), cx);
                return;
            }
        };
        let operation = match change {
            Some(change) => {
                let Some(space) = &self.space else {
                    self.notify_error("Herdr Space no longer exists".into(), cx);
                    return;
                };
                Some((space.id.clone(), change))
            }
            None => None,
        };
        let existing = self.space.as_ref().map(|space| space.id.clone());
        let version = self.layout_version;
        self.editing = true;
        cx.spawn_in(window, async move |this, cx| {
            let result = match operation {
                None => target
                    .create(&client, existing.as_deref(), version)
                    .await
                    .map(Some),
                Some((space, change)) => target.change(&client, &space, change).await.map(|_| None),
            };
            this.update_in(cx, |this, window, cx| {
                this.editing = false;
                if let Err(error) = &result {
                    this.notify_error(format!("{error:#}"), cx);
                }
                if this.target.as_ref() == Some(&target) {
                    this.pending_tab = result.ok().flatten();
                    this.revision = 0;
                    this.refresh(window, cx);
                }
            })?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    pub fn close_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(active) = &self.active {
            self.close(active.tab.clone(), window, cx);
        }
    }

    fn close(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tab(&id) else { return };
        if !tab.single {
            self.notify_error(
                "Close split or custom tabs in Herdr to preserve their layout.".into(),
                cx,
            );
            return;
        }
        let Some(address) = tab.addresses.first().cloned() else {
            return;
        };
        let target = self.target.clone();
        let answer=window.prompt(PromptLevel::Warning,&format!("End Herdr terminal {address}?"),Some("This stops the running program for every client. Closing the last tab also removes its Space."),&["End Terminal","Cancel"],cx);
        cx.spawn_in(window, async move |this, cx| {
            if answer.await == Ok(0) {
                this.update_in(cx, |this, window, cx| {
                    if this.target == target {
                        this.edit(Some(Change::Close { tab: id, address }), window, cx);
                    }
                })
                .log_err();
            }
        })
        .detach();
    }

    fn rename(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tab(&id) else { return };
        let address = self.tab_address(tab);
        let record = address
            .and_then(|address| self.connection.read(cx).records.get(address))
            .unwrap_or(&Value::Null);
        let initial_title = tab_title(&tab.name, record, address.map(String::as_str));
        let editor = cx.new(|cx| Editor::single_line(window, cx));
        editor.update(cx, |editor, cx| {
            editor.set_text(initial_title.clone(), window, cx);
            editor.select_all(&SelectAll, window, cx);
            editor.focus_handle(cx).focus(window, cx);
        });
        let subscription = cx.subscribe(&editor, |this, _, event, cx| {
            if matches!(event, editor::EditorEvent::Blurred) {
                this.rename = None;
                cx.notify();
            }
        });
        self.rename = Some(TabRename {
            tab: id,
            initial_title,
            editor,
            _subscription: subscription,
        });
        cx.notify();
    }

    fn finish_rename(&mut self, save: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(rename) = self.rename.take()
            && save
        {
            let name = rename.editor.read(cx).text(cx).trim().to_owned();
            // The live title can change during editing. Confirming the original text must not pin it.
            if name != rename.initial_title.trim()
                && self.tab(&rename.tab).is_some_and(|tab| tab.name != name)
            {
                self.edit(
                    Some(Change::Rename {
                        tab: rename.tab,
                        name,
                    }),
                    window,
                    cx,
                );
            }
        }
        if let Some(surface) = self
            .active
            .as_ref()
            .and_then(|active| active.surface.upgrade())
        {
            surface.focus_handle(cx).focus(window, cx);
        }
        cx.notify();
    }

    fn hide(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(active) = self.active.take()
            && let Some(pane) = active.pane.upgrade()
        {
            pane.update(cx, |pane, cx| {
                if pane
                    .alternate_content()
                    .is_some_and(|view| view.entity_id() == active.surface.entity_id())
                {
                    let focused = pane.has_focus(window, cx);
                    pane.set_alternate_content(None, cx);
                    if focused {
                        pane.focus_active_item(window, cx);
                    }
                }
            });
        }
        cx.notify();
    }

    fn select(&mut self, id: String, next: bool, window: &mut Window, cx: &mut Context<Self>) {
        let (_, target) = match self.ready(cx) {
            Ok(pair) => pair,
            Err(error) => {
                self.notify_error(format!("{error:#}"), cx);
                return;
            }
        };
        let Some(tab) = self.tab(&id) else { return };
        if let Some(active) = &self.active
            && active.tab == id
            && !next
            && let Some(surface) = active.surface.upgrade()
        {
            surface.focus_handle(cx).focus(window, cx);
            return;
        }
        let index = self
            .history
            .get(&id)
            .and_then(|(_, last)| tab.addresses.iter().position(|address| address == last))
            .map_or(0, |index| (index + usize::from(next)) % tab.addresses.len());
        let Some(address) = tab.addresses.get(index).cloned() else {
            self.notify_error("This Herdr tab does not contain a terminal.".into(), cx);
            return;
        };
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let pane = workspace.read(cx).active_pane().clone();
        let Some(space) = &self.space else { return };
        let session = Session {
            target,
            space: space.id.clone(),
            tab: id,
            address,
        };
        let timestamp = pane.read(cx).next_activation_timestamp();
        let content = self.activate_session(&session, &pane, timestamp, window, cx);
        let bar = cx.entity().downgrade();
        let location = AlternateLocation {
            id: format!(
                "{}:{}:{}",
                session.target.address(&session.space),
                session.tab,
                session.address
            )
            .into(),
            restore: Arc::new(move |pane, timestamp, window, cx| {
                bar.upgrade()?.update(cx, |bar, cx| {
                    if bar.client_for(&session.target, cx).is_err()
                        || bar.space.as_ref()?.id != session.space
                        || !bar.tab(&session.tab)?.addresses.contains(&session.address)
                        || !bar
                            .connection
                            .read(cx)
                            .records
                            .contains_key(&session.address)
                    {
                        return None;
                    }
                    Some(bar.activate_session(&session, pane, timestamp, window, cx))
                })
            }),
        };
        pane.update(cx, |pane, cx| {
            pane.show_alternate(location, timestamp, content, window, cx);
        });
    }

    fn activate_session(
        &mut self,
        session: &Session,
        pane: &Entity<Pane>,
        timestamp: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (gpui::AnyView, gpui::FocusHandle) {
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.pane.entity_id() != pane.entity_id())
        {
            self.hide(window, cx);
        }
        self.history
            .insert(session.tab.clone(), (timestamp, session.address.clone()));
        let bar = cx.entity().downgrade();
        let surface = self
            .surfaces
            .entry(session.address.clone())
            .or_insert_with(|| {
                cx.new(|cx| {
                    Surface::new(
                        bar,
                        self.workspace.clone(),
                        &self.project,
                        self.connection.clone(),
                        session.address.clone(),
                        session.target.clone(),
                        window,
                        cx,
                    )
                })
            })
            .clone();
        let focus = surface.focus_handle(cx);
        let subscription = cx.observe(pane, |this, pane, cx| {
            if let Some(active) = &this.active
                && pane
                    .read(cx)
                    .alternate_content()
                    .is_none_or(|view| view.entity_id() != active.surface.entity_id())
            {
                this.active = None;
                cx.notify();
            }
        });
        self.active = Some(Active {
            tab: session.tab.clone(),
            address: session.address.clone(),
            pane: pane.downgrade(),
            surface: surface.downgrade(),
            focus: focus.clone(),
            seen: None,
            _subscription: subscription,
        });
        self.scroll_to_active(cx);
        cx.notify();
        (surface.into(), focus)
    }

    fn tab_address<'a>(&'a self, tab: &'a Tab) -> Option<&'a String> {
        self.history
            .get(&tab.id)
            .map(|(_, address)| address)
            .filter(|address| tab.addresses.contains(address))
            .or_else(|| tab.addresses.first())
    }

    fn switcher_tabs(&self, bar: &Entity<Self>, cx: &App) -> Vec<CenterTab> {
        let Some(space) = &self.space else {
            return Vec::new();
        };
        let records = &self.connection.read(cx).records;
        space
            .tabs
            .iter()
            .filter_map(|tab| {
                let address = self.tab_address(tab)?;
                let record = records.get(address).unwrap_or(&Value::Null);
                let bar = bar.downgrade();
                let id = tab.id.clone();
                let space_id = space.id.clone();
                let target = self.target.clone();
                Some(CenterTab {
                    id: id.clone().into(),
                    title: tab_title(&tab.name, record, Some(address)).into(),
                    icon: terminal_icon(record),
                    status: self
                        .tab_status(Some(address), record)
                        .map(AgentStatus::icon),
                    timestamp: self.history.get(&id).map(|(timestamp, _)| *timestamp),
                    activate: Rc::new(move |window, cx| {
                        if let Some(bar) = bar.upgrade() {
                            bar.update(cx, |bar, cx| {
                                if bar.target == target
                                    && bar.space.as_ref().is_some_and(|space| space.id == space_id)
                                {
                                    bar.select(id.clone(), false, window, cx);
                                }
                            });
                        }
                    }),
                })
            })
            .collect()
    }

    fn scroll_to_active(&self, cx: &mut Context<Self>) {
        if let Some(space) = &self.space
            && let Some(active) = &self.active
            && let Some(index) = space.tabs.iter().position(|tab| tab.id == active.tab)
        {
            let scroll = self.scroll.clone();
            cx.defer(move |_| scroll.scroll_to_item(index));
        }
    }

    pub fn client_for(&self, target: &Target, cx: &App) -> Result<Arc<Client>> {
        let (client, current) = self.ready(cx)?;
        ensure!(&current == target, "Herdr machine changed");
        Ok(client)
    }

    fn tab_menu(
        bar: &Entity<Self>,
        id: &str,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Entity<ContextMenu>> {
        let this = bar.read(cx);
        let tab = this.tab(id)?;
        let single = tab.single;
        let change = this.tab_read_change(tab, cx);
        let rename = id.to_owned();
        let close = id.to_owned();
        Some(ContextMenu::build(window, cx, |mut menu, window, _| {
            if let Some(change) = change {
                let id = id.to_owned();
                menu = menu
                    .entry(
                        if change.read {
                            "Mark as Read"
                        } else {
                            "Mark as Unread"
                        },
                        None,
                        window.handler_for(bar, move |bar, _, cx| {
                            bar.change_read(&id, &change, cx);
                        }),
                    )
                    .separator();
            }
            menu = menu.entry(
                "Rename Tab",
                None,
                window.handler_for(bar, move |bar, window, cx| {
                    bar.rename(rename.clone(), window, cx);
                }),
            );
            if single {
                menu = menu.entry(
                    "Close Tab",
                    None,
                    window.handler_for(bar, move |bar, window, cx| {
                        bar.close(close.clone(), window, cx);
                    }),
                );
            }
            menu
        }))
    }

    fn tab_status(&self, address: Option<&str>, record: &Value) -> Option<AgentStatus> {
        if self.error.is_some() {
            return Some(AgentStatus::Disconnected);
        }
        let pending = address.and_then(|address| self.pending_seen.get(address).copied());
        agent_status(record, pending)
    }

    fn tab_read_change(&self, tab: &Tab, cx: &App) -> Option<ReadChange> {
        let address = self.tab_address(tab)?;
        let record = self.connection.read(cx).records.get(address)?;
        let turn = record["turn"].as_u64()?;
        if turn == 0 || !matches!(reported_state(record), Some("done" | "idle")) {
            return None;
        }
        let read = match self.tab_status(Some(address), record)? {
            AgentStatus::Unread => true,
            AgentStatus::Done | AgentStatus::Idle => false,
            _ => return None,
        };
        Some(ReadChange {
            address: address.clone(),
            turn,
            read,
        })
    }

    fn change_read(&mut self, id: &str, change: &ReadChange, cx: &mut Context<Self>) {
        if self
            .tab(id)
            .and_then(|tab| self.tab_read_change(tab, cx))
            .as_ref()
            != Some(change)
        {
            return;
        }
        let (client, _) = match self.ready(cx) {
            Ok(pair) => pair,
            Err(error) => {
                self.notify_error(format!("{error:#}"), cx);
                return;
            }
        };
        // Restoring focus after dismissing the menu is not another visit to this turn.
        if let Some(active) = &mut self.active
            && active.address == change.address
        {
            active.seen = Some(change.turn);
        }
        let seen = if change.read {
            change.turn
        } else {
            change.turn - 1
        };
        self.write_seen(client, change.address.clone(), seen, cx);
    }

    pub fn mark_seen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(active) = &mut self.active else {
            return;
        };
        if !window.is_window_active() || !active.focus.contains_focused(window, cx) {
            return;
        }
        let hub = self.connection.read(cx);
        let Some(client) = hub.client.clone() else {
            return;
        };
        let Some(record) = hub.records.get(&active.address) else {
            return;
        };
        let Some(turn) = record["turn"].as_u64() else {
            return;
        };
        if active.seen == Some(turn) || record["status"].is_null() {
            return;
        }
        active.seen = Some(turn);
        let seen = self
            .pending_seen
            .get(&active.address)
            .copied()
            .or_else(|| seen_turn(record));
        if seen.is_some_and(|seen| seen >= turn) {
            return;
        }
        let address = active.address.clone();
        self.write_seen(client, address, turn, cx);
    }

    fn write_seen(
        &mut self,
        client: Arc<Client>,
        address: String,
        mut seen: u64,
        cx: &mut Context<Self>,
    ) {
        // A quick return to a tab must not race its still-pending mark-unread request.
        cx.notify();
        if self.pending_seen.insert(address.clone(), seen).is_some() {
            return;
        }
        cx.spawn(async move |this, cx| {
            loop {
                let result = client
                    .call(
                        "terminal.label",
                        json!({"terminal":address,"labels":{"herdr.seen":seen.to_string()}}),
                    )
                    .await;
                let next = this.update(cx, |this, cx| {
                    if let Err(error) = result {
                        this.notify_error(format!("{error:#}"), cx);
                    }
                    let latest = this.pending_seen.get(&address).copied()?;
                    if latest != seen {
                        return Some(latest);
                    }
                    this.pending_seen.remove(&address);
                    cx.notify();
                    None
                })?;
                let Some(next) = next else { break };
                seen = next;
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }
}

fn tab_title(name: &str, record: &Value, address: Option<&str>) -> String {
    if !name.trim().is_empty() {
        return name.to_owned();
    }
    let status = &record["status"];
    let app = status["app"].as_str();
    let mut title = record["title"].as_str().map(str::trim);
    let pi = app.is_some_and(|app| app.eq_ignore_ascii_case("pi"));
    // Pi also uses msg for permission prompts, errors and compaction progress.
    if pi
        && matches!(status["state"].as_str(), Some("working" | "done"))
        && let Some(session) = status["msg"].as_str().map(str::trim)
        && !session.is_empty()
        && session != "Compacting context"
    {
        return session.to_owned();
    }
    if let Some(rest) = title.and_then(|title| {
        title
            .strip_prefix("π - ")
            .or_else(|| title.strip_prefix("pi - "))
    }) {
        title = rest.rsplit_once(" - ").map(|(session, _)| session);
    }
    let title = title.filter(|title| {
        !title.starts_with(['/', '~', '\\'])
            && !title
                .as_bytes()
                .get(1..3)
                .is_some_and(|prefix| prefix == b":\\" || prefix == b":/")
            && !title.contains('@')
            && Some(*title) != address
    });
    [
        status["title"].as_str(),
        title,
        app,
        record["foreground"]["name"].as_str(),
        address,
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .find(|value| !value.is_empty())
    .unwrap_or("Herdr")
    .to_owned()
}

fn seen_turn(record: &Value) -> Option<u64> {
    record["labels"]["herdr.seen"].as_str()?.parse().ok()
}

fn agent_icon(name: &str) -> Option<IconName> {
    let name = name.trim().rsplit(['/', '\\']).next()?.to_ascii_lowercase();
    match name.strip_suffix(".exe").unwrap_or(&name) {
        "pi" | "pi-coding-agent" => Some(IconName::AiPi),
        "claude" | "claude-code" | "claude code" => Some(IconName::AiClaude),
        "codex" | "codex-cli" => Some(IconName::AiOpenAi),
        "gemini" | "gemini-cli" => Some(IconName::AiGemini),
        "opencode" | "opencode-ai" => Some(IconName::AiOpenCode),
        _ => None,
    }
}

fn terminal_icon(record: &Value) -> IconName {
    let foreground = &record["foreground"];
    let arguments = if foreground.is_null() {
        &record["argv"]
    } else {
        &foreground["argv"]
    };
    let executable = arguments.get(0).and_then(Value::as_str);
    let process = foreground["name"].as_str();
    if let Some(icon) = [record["status"]["app"].as_str(), process, executable]
        .into_iter()
        .flatten()
        .find_map(agent_icon)
    {
        return icon;
    }

    // Node-based agents share a process name. Only inspect the launcher, never prompt arguments.
    let runtime = process
        .or(executable)
        .unwrap_or_default()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let Some(script) = arguments.get(1).and_then(Value::as_str) else {
        return IconName::Terminal;
    };
    if !matches!(runtime.as_str(), "node" | "node.exe" | "bun" | "bun.exe")
        || script.starts_with('-')
    {
        return IconName::Terminal;
    }
    let script = script.replace('\\', "/").to_ascii_lowercase();
    if let Some((_, package)) = script.rsplit_once("/node_modules/") {
        for (prefix, icon) in [
            ("@earendil-works/pi-coding-agent/", IconName::AiPi),
            ("@mariozechner/pi-coding-agent/", IconName::AiPi),
            ("@anthropic-ai/claude-code/", IconName::AiClaude),
            ("@openai/codex/", IconName::AiOpenAi),
            ("@google/gemini-cli/", IconName::AiGemini),
            ("opencode-ai/", IconName::AiOpenCode),
        ] {
            if package.starts_with(prefix) {
                return icon;
            }
        }
    }
    agent_icon(&script).unwrap_or(IconName::Terminal)
}

#[derive(PartialEq, Eq)]
struct ReadChange {
    address: String,
    turn: u64,
    read: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum AgentStatus {
    Idle,
    Working,
    Blocked,
    Error,
    Unread,
    Done,
    Disconnected,
}

fn reported_state(record: &Value) -> Option<&str> {
    record["status"]["state"]
        .as_str()
        .or_else(|| record["status"].as_str())
}

fn agent_status(record: &Value, pending_seen: Option<u64>) -> Option<AgentStatus> {
    Some(match reported_state(record) {
        Some("working") => AgentStatus::Working,
        Some("blocked") => AgentStatus::Blocked,
        Some("error") => AgentStatus::Error,
        Some("done" | "idle")
            if record["turn"].as_u64().unwrap_or_default()
                > pending_seen
                    .or_else(|| seen_turn(record))
                    .unwrap_or_default() =>
        {
            AgentStatus::Unread
        }
        Some("done") => AgentStatus::Done,
        Some("idle") => AgentStatus::Idle,
        _ if terminal_icon(record) != IconName::Terminal => AgentStatus::Idle,
        _ => return None,
    })
}

impl AgentStatus {
    fn icon(self) -> Icon {
        match self {
            AgentStatus::Disconnected => Icon::new(IconName::Warning).color(Color::Muted),
            AgentStatus::Working => Icon::new(IconName::ArrowCircle)
                .color(Color::Accent)
                .with_rotate_animation(2),
            AgentStatus::Blocked => Icon::new(IconName::Warning).color(Color::Warning),
            AgentStatus::Error => Icon::new(IconName::XCircle).color(Color::Error),
            AgentStatus::Unread => Icon::new(IconName::Circle).color(Color::Success),
            AgentStatus::Done => Icon::new(IconName::Check).color(Color::Muted),
            AgentStatus::Idle => Icon::new(IconName::CircleOutlined).color(Color::Muted),
        }
        .size(IconSize::XSmall)
    }
}

impl Render for Bar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(space) = self.space.as_ref().filter(|space| !space.tabs.is_empty()) else {
            return div().h_0().into_any_element();
        };
        let colors = cx.theme().colors();
        let settings = HerdrSettings::get_global(cx);
        let mut tabs = h_flex()
            .id("herdr-tabs")
            .h_full()
            .flex_1()
            .min_w_0()
            .gap(px(2.))
            .overflow_x_scroll()
            .track_scroll(&self.scroll);
        for (index, tab) in space.tabs.iter().enumerate() {
            let rename = self.rename.as_ref().filter(|rename| rename.tab == tab.id);
            let active = self
                .active
                .as_ref()
                .is_some_and(|active| active.tab == tab.id);
            let address = self.tab_address(tab);
            let record = address
                .and_then(|address| self.connection.read(cx).records.get(address))
                .unwrap_or(&Value::Null);
            let title = rename.map_or_else(
                || tab_title(&tab.name, record, address.map(String::as_str)),
                |rename| rename.initial_title.clone(),
            );
            let color = if active { Color::Default } else { Color::Muted };
            let id = tab.id.clone();
            let close = id.clone();
            let next_pane = id.clone();
            let drop_target = id.clone();
            let tooltip = self.error.clone().unwrap_or_else(|| {
                format!(
                    "{title} · {}",
                    address.map(String::as_str).unwrap_or_default()
                )
            });
            let pinned = record["labels"]["herdr.pinned"]
                .as_str()
                .is_some_and(|value| !value.is_empty());
            let status = self.tab_status(address.map(String::as_str), record);
            let mut element = h_flex()
                .id(("herdr-tab", index))
                .debug_selector(move || format!("TAB-herdr-tab-{index}"))
                .flex_none()
                .min_w(px(settings.min_tab_width as f32))
                .max_w(px(settings.max_tab_width as f32))
                .h(px(24.))
                .px(px(8.))
                .justify_center()
                .gap(px(4.))
                .rounded_sm()
                .when(active, |tab| tab.bg(colors.ghost_element_selected))
                .when(!active && rename.is_none(), |tab| {
                    tab.hover(|style| style.bg(colors.ghost_element_hover))
                })
                .child(
                    h_flex()
                        .debug_selector(move || format!("herdr-tab-content-{index}"))
                        .min_w_0()
                        .gap(px(4.))
                        .when(pinned, |content| {
                            content.child(
                                Icon::new(IconName::Pin)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                            )
                        })
                        .child(
                            Icon::new(terminal_icon(record))
                                .size(IconSize::Small)
                                .color(color),
                        )
                        .child(
                            div()
                                .debug_selector(move || format!("herdr-tab-title-{index}"))
                                .min_w_0()
                                .relative()
                                .top(-px(1.))
                                .child(
                                    Label::new(title.clone())
                                        .color(color)
                                        .truncate()
                                        .when(rename.is_some(), |label| label.alpha(0.)),
                                )
                                .when_some(rename, |title, rename| {
                                    title.child(
                                        h_flex()
                                            .debug_selector(move || {
                                                format!("herdr-tab-rename-{index}")
                                            })
                                            .absolute()
                                            .top_0()
                                            .left_0()
                                            .size_full()
                                            .overflow_hidden()
                                            .child(rename.editor.clone()),
                                    )
                                }),
                        )
                        .when_some(status, |content, status| {
                            content.child(
                                h_flex()
                                    .debug_selector(move || format!("herdr-tab-status-{index}"))
                                    .flex_none()
                                    .ml(px(2.))
                                    .child(status.icon()),
                            )
                        }),
                );
            if !tab.single && tab.addresses.len() > 1 {
                element = element.child(
                    IconButton::new(("next-pane", index), IconName::ChevronRight)
                        .icon_size(IconSize::Small)
                        .tooltip(Tooltip::text("Next terminal in this tab"))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.select(next_pane.clone(), true, window, cx);
                        })),
                );
            }
            if rename.is_some() {
                tabs = tabs.child(
                    element
                        .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                            this.finish_rename(true, window, cx)
                        }))
                        .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| {
                            this.finish_rename(false, window, cx)
                        })),
                );
                continue;
            }
            element = element
                .cursor_pointer()
                .tooltip(Tooltip::text(tooltip))
                .on_drag(
                    DragTab {
                        bar: cx.entity().downgrade(),
                        id: id.clone(),
                        title,
                    },
                    |tab, _, _, cx| cx.new(|_| tab.clone()),
                )
                .on_drop(cx.listener(move |this, drag: &DragTab, window, cx| {
                    if drag.bar.entity_id() == cx.entity_id() && drag.id != drop_target {
                        this.edit(
                            Some(Change::Move {
                                tab: drag.id.clone(),
                                to: drop_target.clone(),
                            }),
                            window,
                            cx,
                        );
                    }
                }))
                .on_click(
                    cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                        if event.click_count() > 1 {
                            this.rename(id.clone(), window, cx);
                        } else {
                            this.select(id.clone(), false, window, cx);
                        }
                    }),
                );
            if tab.single {
                element = element.on_aux_click(cx.listener(
                    move |this, event: &gpui::ClickEvent, window, cx| {
                        if event.is_middle_click() {
                            cx.stop_propagation();
                            this.close(close.clone(), window, cx);
                        }
                    },
                ));
            }
            let bar = cx.entity().downgrade();
            let id = tab.id.clone();
            tabs = tabs.child(
                div().flex_none().child(
                    right_click_menu(format!("herdr-tab-menu-{}-{id}", space.id))
                        .trigger(move |_, _, _| element)
                        .maybe_menu(move |window, cx| {
                            Self::tab_menu(&bar.upgrade()?, &id, window, cx)
                        }),
                ),
            );
        }
        h_flex()
            .debug_selector(|| "herdr-session-bar".into())
            .relative()
            .flex_none()
            .w_full()
            .h(px(30.))
            .px(px(4.))
            .gap(px(4.))
            .bg(colors.tab_bar_background)
            .child(tabs)
            .child(
                IconButton::new("new-herdr", IconName::Plus)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::text("New Herdr Terminal"))
                    .on_click(cx.listener(|this, _, window, cx| this.edit(None, window, cx))),
            )
            .child(
                div()
                    .debug_selector(|| "herdr-session-divider".into())
                    .absolute()
                    .bottom_0()
                    .left_0()
                    .right_0()
                    .h(px(1.))
                    .bg(colors.border),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use workspace::{AppState, MultiWorkspace};

    #[test]
    fn agent_identity_is_independent_of_status_and_shell_arguments() {
        for (app, icon) in [
            ("Pi", IconName::AiPi),
            ("claude-code", IconName::AiClaude),
            ("codex", IconName::AiOpenAi),
            ("gemini-cli", IconName::AiGemini),
            ("opencode", IconName::AiOpenCode),
        ] {
            for state in ["idle", "working", "blocked", "done", "error"] {
                let record = json!({"status":{"app":app,"state":state},"turn":1,"foreground":{"name":"node.exe"}});
                assert_eq!(terminal_icon(&record), icon);
                assert!(agent_status(&record, None).is_some());
            }
        }
        let seen =
            json!({"status":{"app":"pi","state":"done"},"turn":2,"labels":{"herdr.seen":"2"}});
        assert_eq!(agent_status(&seen, None), Some(AgentStatus::Done));
        assert_eq!(agent_status(&seen, Some(1)), Some(AgentStatus::Unread));
        let pi = json!({"foreground":{"name":"node.exe","argv":["node",r"C:\node_modules\@earendil-works\pi-coding-agent\dist\bundle\cli.js"]}});
        assert_eq!(terminal_icon(&pi), IconName::AiPi);
        assert_eq!(agent_status(&pi, None), Some(AgentStatus::Idle));
        assert_eq!(
            terminal_icon(&json!({"foreground":{"name":"Claude.EXE"}})),
            IconName::AiClaude
        );
        assert_eq!(
            terminal_icon(&json!({"argv":["/usr/bin/codex"]})),
            IconName::AiOpenAi
        );
        for record in [
            json!({"foreground":{"name":"node.exe","argv":["node","server.js","pi"]}}),
            json!({"foreground":{"name":"pwsh.exe","argv":["pwsh","codex"]},"argv":["claude"]}),
            json!({"title":"pi","foreground":{"name":"bash"}}),
        ] {
            assert_eq!(terminal_icon(&record), IconName::Terminal);
            assert!(agent_status(&record, None).is_none());
        }
    }

    #[test]
    fn unread_is_only_shown_for_resting_agents() {
        let mut record = json!({"turn":2,"labels":{"herdr.seen":"1"}});
        for (state, status) in [
            ("working", AgentStatus::Working),
            ("blocked", AgentStatus::Blocked),
            ("error", AgentStatus::Error),
            ("done", AgentStatus::Unread),
            ("idle", AgentStatus::Unread),
        ] {
            record["status"] = json!({"state":state,"app":"pi"});
            assert_eq!(agent_status(&record, None), Some(status));
        }
        record["labels"]["herdr.seen"] = json!("2");
        assert_eq!(agent_status(&record, None), Some(AgentStatus::Idle));
        record["status"] = json!("done");
        assert_eq!(agent_status(&record, None), Some(AgentStatus::Done));
    }

    fn open_tab_menu(visual: &mut gpui::VisualTestContext, tab: &'static str) {
        let position = visual.debug_bounds(tab).expect("terminal tab").center();
        visual.simulate_mouse_move(position, None, gpui::Modifiers::default());
        visual.simulate_mouse_down(
            position,
            gpui::MouseButton::Right,
            gpui::Modifiers::default(),
        );
        visual.simulate_mouse_up(
            position,
            gpui::MouseButton::Right,
            gpui::Modifiers::default(),
        );
    }

    fn click_menu_item(visual: &mut gpui::VisualTestContext, item: &'static str) {
        let position = visual.debug_bounds(item).expect(item).center();
        visual.simulate_click(position, gpui::Modifiers::default());
    }

    #[test]
    fn session_titles_prefer_names_over_app_and_ignore_transient_messages() {
        let mut record = json!({"status":{"app":"pi","state":"working","msg":"Review build"},"title":"π - Review build - zed"});
        assert_eq!(tab_title("Custom", &record, None), "Custom");
        assert_eq!(tab_title("", &record, None), "Review build");
        for (state, message) in [
            ("working", "Compacting context"),
            ("blocked", "Allow?"),
            ("error", "failed"),
        ] {
            record["status"]["state"] = json!(state);
            record["status"]["msg"] = json!(message);
            assert_eq!(tab_title("", &record, None), "Review build");
        }
        record["title"] = json!("π - zed");
        assert_eq!(tab_title("", &record, None), "pi");
        let agent = json!({"status":{"app":"agent","state":"working","msg":"progress"},"title":"Review session"});
        assert_eq!(tab_title("", &agent, None), "Review session");
        let shell = json!({"title":r"C:\work\zed", "foreground":{"name":"pwsh"}});
        assert_eq!(tab_title("", &shell, None), "pwsh");
    }

    fn set_herdr_settings(settings: Value, cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store
                    .set_user_settings(&json!({"herdr":settings}).to_string(), cx)
                    .result()
                    .expect("valid Herdr settings");
            });
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn missing_or_disabled_herdr_does_not_start_sessions(cx: &mut TestAppContext) {
        cx.update(|cx| install(None, cx));
        let (_, workspace, window) = crate::tests::init_test_with_window(cx).await;
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        visual.update(|window, cx| {
            assert!(!cx.has_global::<Integration>());
            assert!(!window.is_action_available(&Toggle, cx));
            assert!(!window.is_action_available(&NewTerminal, cx));
            let settings = HerdrSettings::get_global(cx);
            assert!(settings.enabled);
            assert_eq!((settings.min_tab_width, settings.max_tab_width), (100, 280));
        });
        set_herdr_settings(
            json!({"enabled":false,"min_tab_width":125,"max_tab_width":95}),
            cx,
        );
        cx.update(|cx| {
            workspace::AppState::set_global(workspace.read(cx).app_state().clone(), cx);
            install(Some(PathBuf::from("unused-hc")), cx);
        });
        cx.run_until_parked();
        visual.update(|window, cx| {
            assert!(cx.global::<Integration>().connection.is_none());
            assert!(window.is_action_available(&Toggle, cx));
            assert!(!window.is_action_available(&NewTerminal, cx));
            let settings = HerdrSettings::get_global(cx);
            assert_eq!((settings.min_tab_width, settings.max_tab_width), (125, 125));
            assert!(workspace.read(cx).center_tabs(cx).is_empty());
        });
        assert!(visual.debug_bounds("herdr-session-bar").is_none());
    }

    #[gpui::test]
    async fn editor_activation_restores_original_item(cx: &mut TestAppContext) {
        let (project, workspace, window) = crate::tests::init_test_with_window(cx).await;
        let (pane, _, editor) =
            crate::tests::add_display_only_terminal(&project, window, true, false, cx);
        let connection = cx.new(|_| {
            let mut connection = Connection::default();
            connection
                .records
                .insert("t1".into(), json!({"foreground":{"name":"pwsh"}}));
            connection.records.insert(
                "t2".into(),
                json!({"status":{"app":"pi","state":"working"},"labels":{"herdr.pinned":"1"}}),
            );
            connection.records.insert(
                "t3".into(),
                json!({"status":{"app":"pi","state":"done"},"turn":1,"labels":{"herdr.seen":"1"}}),
            );
            connection
        });
        let bar = window
            .update(cx, |_, window, cx| {
                let bar =
                    cx.new(|cx| Bar::new(workspace.downgrade(), project, connection, window, cx));
                bar.update(cx, |bar, cx| {
                    bar.space = Some(Space {
                        id: "space".into(),
                        tabs: vec![
                            Tab {
                                id: "tab".into(),
                                name: String::new(),
                                addresses: vec!["t1".into()],
                                single: true,
                            },
                            Tab {
                                id: "long".into(),
                                name: "A long session name covering the entire width of the terminal tab".repeat(3),
                                addresses: vec!["t2".into()],
                                single: true,
                            },
                            Tab {
                                id: "short-agent".into(),
                                name: "Pi".into(),
                                addresses: vec!["t3".into()],
                                single: true,
                            },
                            Tab {
                                id: "long-terminal".into(),
                                name: "Terminal".repeat(12),
                                addresses: vec!["t4".into()],
                                single: true,
                            },
                        ],
                    });
                    cx.notify();
                });
                let entries = bar.read(cx).switcher_tabs(&bar, cx);
                assert!(entries.first().is_some_and(|tab| tab.icon == IconName::Terminal && tab.status.is_none()));
                assert!(entries.get(1).is_some_and(|tab| tab.icon == IconName::AiPi && tab.status.is_some()));
                workspace.update(cx, |workspace, cx| {
                    workspace.set_center_header(Some(bar.clone().into()), cx)
                });
                let content = cx.new(|cx| Editor::single_line(window, cx));
                pane.update(cx, |pane, cx| {
                    let focus = content.focus_handle(cx);
                    pane.set_alternate_content(Some((content.into(), focus)), cx)
                });
                bar
            })
            .expect("window");
        cx.run_until_parked();
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        let bounds = visual.debug_bounds("TAB-herdr-tab-0").expect("Herdr tab");
        let long = visual
            .debug_bounds("TAB-herdr-tab-1")
            .expect("Long Herdr tab");
        let row = visual
            .debug_bounds("herdr-session-bar")
            .expect("Session bar");
        let divider = visual
            .debug_bounds("herdr-session-divider")
            .expect("Bottom divider");
        let short_content = visual
            .debug_bounds("herdr-tab-content-0")
            .expect("Short title and icon");
        let long_content = visual
            .debug_bounds("herdr-tab-content-1")
            .expect("Long title and icon");
        let title = visual.debug_bounds("herdr-tab-title-0").expect("Tab title");
        assert!((short_content.center().y - title.center().y - px(1.)).abs() <= px(0.5));
        assert!((bounds.center().x - short_content.center().x).abs() <= px(1.));
        let icon_width = visual.update(|window, _| IconSize::Small.rems() * window.rem_size());
        assert!((title.left() - short_content.left() - icon_width - px(4.)).abs() <= px(1.));
        assert!((short_content.right() - title.right()).abs() <= px(1.));
        assert!(visual.debug_bounds("herdr-tab-status-0").is_none());
        let short_agent = visual.debug_bounds("TAB-herdr-tab-2").expect("Short agent");
        let agent_content = visual
            .debug_bounds("herdr-tab-content-2")
            .expect("Agent content");
        assert!((short_agent.center().x - agent_content.center().x).abs() <= px(1.));
        for (content, title, status) in [
            (long_content, "herdr-tab-title-1", "herdr-tab-status-1"),
            (agent_content, "herdr-tab-title-2", "herdr-tab-status-2"),
        ] {
            let title = visual.debug_bounds(title).expect("Agent title");
            let status = visual.debug_bounds(status).expect("Agent status");
            let pin_width = if content == long_content {
                visual.update(|window, _| IconSize::XSmall.rems() * window.rem_size()) + px(4.)
            } else {
                px(0.)
            };
            assert!(
                (title.left() - content.left() - pin_width - icon_width - px(4.)).abs() <= px(1.)
            );
            assert!((status.left() - title.right() - px(6.)).abs() <= px(1.));
            assert!((content.right() - status.right()).abs() <= px(1.));
        }
        let terminal = visual
            .debug_bounds("TAB-herdr-tab-3")
            .expect("Long terminal");
        let terminal_content = visual
            .debug_bounds("herdr-tab-content-3")
            .expect("Terminal content");
        for (tab, content) in [(long, long_content), (terminal, terminal_content)] {
            assert!((content.left() - tab.left() - px(8.)).abs() <= px(1.));
            assert!((tab.right() - content.right() - px(8.)).abs() <= px(1.));
        }
        assert_eq!(bounds.size.width, px(100.));
        assert_eq!(long.size.width, px(280.));
        assert_eq!(long.left() - bounds.right(), px(2.));
        assert_eq!(bounds.size.height, px(24.));
        assert_eq!(row.size.height, px(30.));
        assert_eq!(bounds.top() - row.top(), px(3.));
        assert_eq!(row.bottom() - bounds.bottom(), px(3.));
        assert_eq!(divider.size.width, row.size.width);
        assert_eq!(divider.size.height, px(1.));
        assert_eq!(divider.bottom(), row.bottom());
        open_tab_menu(&mut visual, "TAB-herdr-tab-0");
        assert!(visual.debug_bounds("MENU_ITEM-Mark as Read").is_none());
        assert!(visual.debug_bounds("MENU_ITEM-Mark as Unread").is_none());
        let rename = visual.debug_bounds("MENU_ITEM-Rename Tab").expect("Rename");
        let close = visual.debug_bounds("MENU_ITEM-Close Tab").expect("Close");
        let group_gap = close.top() - rename.bottom();
        assert!(group_gap.abs() <= px(1.));
        click_menu_item(&mut visual, "MENU_ITEM-Close Tab");
        assert!(cx.has_pending_prompt());
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        open_tab_menu(&mut visual, "TAB-herdr-tab-2");
        let mark = visual
            .debug_bounds("MENU_ITEM-Mark as Unread")
            .expect("Unread");
        let rename = visual.debug_bounds("MENU_ITEM-Rename Tab").expect("Rename");
        let close = visual.debug_bounds("MENU_ITEM-Close Tab").expect("Close");
        assert!(rename.top() - mark.bottom() > group_gap);
        assert_eq!(close.top() - rename.bottom(), group_gap);
        visual.dispatch_action(menu::Cancel);
        open_tab_menu(&mut visual, "TAB-herdr-tab-0");
        click_menu_item(&mut visual, "MENU_ITEM-Rename Tab");
        assert_eq!(visual.debug_bounds("TAB-herdr-tab-0"), Some(bounds));
        assert_eq!(visual.debug_bounds("herdr-tab-rename-0"), Some(title));
        let rename_text = |cx: &TestAppContext| {
            bar.read_with(cx, |bar, cx| {
                bar.rename
                    .as_ref()
                    .expect("renaming")
                    .editor
                    .read(cx)
                    .text(cx)
            })
        };
        assert_eq!(rename_text(cx), "pwsh");
        visual.simulate_input("Shell");
        assert_eq!(rename_text(cx), "Shell");
        visual.dispatch_action(menu::Cancel);
        assert!(bar.read_with(cx, |bar, _| bar.rename.is_none()));
        let agent_title = visual
            .debug_bounds("herdr-tab-title-1")
            .expect("Agent title");
        let status = visual
            .debug_bounds("herdr-tab-status-1")
            .expect("Agent status");
        open_tab_menu(&mut visual, "TAB-herdr-tab-1");
        assert!(visual.debug_bounds("MENU_ITEM-Mark as Unread").is_none());
        click_menu_item(&mut visual, "MENU_ITEM-Rename Tab");
        assert_eq!(visual.debug_bounds("TAB-herdr-tab-1"), Some(long));
        assert_eq!(visual.debug_bounds("herdr-tab-rename-1"), Some(agent_title));
        assert_eq!(visual.debug_bounds("herdr-tab-status-1"), Some(status));
        let full_title = bar.read_with(cx, |bar, _| {
            bar.tab("long").expect("agent tab").name.clone()
        });
        assert_eq!(rename_text(cx), full_title);
        visual.simulate_input("Review");
        assert_eq!(rename_text(cx), "Review");
        visual.dispatch_action(menu::Cancel);
        assert!(bar.read_with(cx, |bar, _| bar.rename.is_none()));
        visual.simulate_mouse_down(
            bounds.center(),
            gpui::MouseButton::Middle,
            gpui::Modifiers::default(),
        );
        visual.simulate_mouse_up(
            bounds.center(),
            gpui::MouseButton::Middle,
            gpui::Modifiers::default(),
        );
        assert!(cx.has_pending_prompt());
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        window
            .update(cx, |_, window, cx| {
                pane.update(cx, |pane, cx| {
                    assert!(pane.alternate_content().is_some());
                    pane.activate_item(0, true, true, window, cx);
                    assert!(pane.alternate_content().is_none());
                    assert_eq!(pane.items_len(), 1);
                    assert_eq!(
                        pane.active_item().map(|item| item.item_id()),
                        Some(editor.entity_id())
                    );
                });
            })
            .expect("window");
    }

    #[gpui::test]
    async fn cached_surfaces_follow_split_addresses_and_project_scope(cx: &mut TestAppContext) {
        let (project, workspace, window) = crate::tests::init_test_with_window(cx).await;
        window
            .update(cx, |_, window, cx| {
                let connection = cx.new(|_| Connection::default());
                let pane = workspace.read(cx).active_pane().clone();
                let bar =
                    cx.new(|cx| Bar::new(workspace.downgrade(), project, connection, window, cx));
                bar.update(cx, |bar, cx| {
                    let target = Target {
                        machine: None,
                        folder: "/project".into(),
                        windows: false,
                    };
                    let layout = |space: &str, addresses: &[&str]| {
                        Some(Space {
                            id: space.into(),
                            tabs: vec![Tab {
                                id: "split".into(),
                                name: String::new(),
                                addresses: addresses
                                    .iter()
                                    .map(|address| address.to_string())
                                    .collect(),
                                single: false,
                            }],
                        })
                    };
                    bar.set_space(
                        Some(target.clone()),
                        layout("first", &["t1", "t2"]),
                        window,
                        cx,
                    );
                    assert!(bar.surfaces.is_empty());
                    let mut session = Session {
                        target: target.clone(),
                        space: "first".into(),
                        tab: "split".into(),
                        address: "t1".into(),
                    };
                    let first = bar
                        .activate_session(&session, &pane, 1, window, cx)
                        .0
                        .entity_id();
                    session.address = "t2".into();
                    let second = bar
                        .activate_session(&session, &pane, 2, window, cx)
                        .0
                        .entity_id();
                    assert_ne!(first, second);
                    let idle = json!({"status":"idle","turn":0});
                    bar.connection.update(cx, |connection, _| {
                        connection.records.insert("t2".into(), idle.clone());
                    });
                    let change = |bar: &Bar, cx: &App| {
                        bar.tab_read_change(bar.tab("split").expect("split tab"), cx)
                    };
                    assert!(change(bar, cx).is_none());
                    bar.connection.update(cx, |connection, _| {
                        connection.records.insert(
                            "t2".into(),
                            json!({"status":"idle","turn":3,"labels":{"herdr.seen":"3"}}),
                        );
                    });
                    assert!(
                        change(bar, cx)
                            .is_some_and(|change| change.address == "t2" && !change.read)
                    );
                    bar.pending_seen.insert("t2".into(), 2);
                    assert!(change(bar, cx).is_some_and(|change| change.read));
                    bar.pending_seen.clear();
                    bar.error = Some("offline".into());
                    assert_eq!(
                        bar.tab_status(Some("t2"), &idle),
                        Some(AgentStatus::Disconnected)
                    );
                    assert!(change(bar, cx).is_none());
                    bar.error = None;
                    bar.set_space(Some(target.clone()), layout("first", &["t2"]), window, cx);
                    assert!(!bar.surfaces.contains_key("t1"));
                    assert_eq!(
                        bar.activate_session(&session, &pane, 3, window, cx)
                            .0
                            .entity_id(),
                        second
                    );
                    bar.set_space(Some(target.clone()), layout("next", &["t2"]), window, cx);
                    assert!(bar.surfaces.is_empty() && bar.active.is_none());
                    session.space = "next".into();
                    let replacement = bar
                        .activate_session(&session, &pane, 4, window, cx)
                        .0
                        .entity_id();
                    assert_ne!(replacement, second);
                    let other = Target {
                        folder: "/other".into(),
                        ..target
                    };
                    bar.set_space(Some(other), layout("next", &["t2"]), window, cx);
                    assert!(bar.surfaces.is_empty() && bar.active.is_none());
                });
            })
            .expect("window");
    }

    #[gpui::test]
    #[ignore = "Requires an empty HC_SESSION with the zed-test- prefix"]
    async fn live_herdr_workspace(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        assert!(
            std::env::var("HC_SESSION").is_ok_and(|name| name.starts_with("zed-test-"))
                && std::env::var_os("HC_SOCKET").is_none()
        );
        let params = cx.update(AppState::test);
        cx.update(|cx| {
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });
        let path = std::env::current_dir().expect("cwd");
        params.fs.create_dir(&path).await.expect("fake project");
        let document = path.join("guide.md");
        params
            .fs
            .as_fake()
            .insert_file(&document, "text\n".repeat(100).into_bytes())
            .await;
        let project = Project::test(params.fs.clone(), [path.as_path()], cx).await;
        params
            .fs
            .create_dir(paths::settings_file().parent().expect("settings directory"))
            .await
            .expect("fake settings directory");
        let created = Rc::new(RefCell::new(None));
        cx.update({
            let created = created.clone();
            move |cx| {
                cx.observe_new(move |_: &mut Bar, _, cx| {
                    *created.borrow_mut() = Some(cx.weak_entity());
                })
                .detach();
            }
        });
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let state = window
            .read_with(cx, |multi, cx| {
                multi.workspace().read(cx).app_state().clone()
            })
            .expect("workspace state");
        cx.update(|cx| {
            AppState::set_global(state, cx);
            init(cx);
        });
        let wait = async |cx: &mut TestAppContext, condition: fn(&Bar, &App) -> bool| {
            let start = std::time::Instant::now();
            loop {
                let bar = created.borrow().as_ref().and_then(WeakEntity::upgrade);
                if let Some(bar) = &bar
                    && bar.read_with(cx, condition)
                {
                    return bar.clone();
                }
                assert!(
                    start.elapsed().as_secs() < 8,
                    "Herdr timeout: {:?}",
                    bar.and_then(|bar| bar.read_with(cx, |bar, _| bar.error.clone()))
                );
                cx.background_executor
                    .timer(std::time::Duration::from_millis(10))
                    .await;
            }
        };
        let bar = wait(cx, |bar, _| bar.target.is_some()).await;
        assert!(bar.read_with(cx, |bar, _| bar.space.is_none()));
        window
            .update(cx, |_, window, cx| {
                window.dispatch_action(Box::new(NewTerminal), cx);
            })
            .expect("new");
        let connected = |bar: &Bar, cx: &App| {
            bar.active
                .as_ref()
                .and_then(|active| active.surface.upgrade())
                .is_some_and(|surface| surface.read(cx).terminal_view().is_some())
        };
        wait(cx, connected).await;
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        let selected = visual
            .debug_bounds("TAB-herdr-tab-0")
            .expect("Selected tab");
        let divider = visual
            .debug_bounds("herdr-session-divider")
            .expect("Bottom divider");
        assert!(visual.debug_bounds("herdr-active-indicator").is_none());
        assert!(selected.bottom() < divider.top());
        let (target, space, tab, address, original_view) = bar.read_with(cx, |bar, cx| {
            let active = bar.active.as_ref().expect("active");
            let view = bar
                .surfaces
                .get(&active.address)
                .expect("cached surface")
                .read(cx)
                .terminal_view()
                .expect("connected view");
            (
                bar.target.clone().expect("target"),
                bar.space.as_ref().expect("space").id.clone(),
                active.tab.clone(),
                active.address.clone(),
                view.downgrade(),
            )
        });
        let store = cx.update(|cx| KeyValueStore::global(cx));
        assert_eq!(
            store
                .scoped("herdr-space-project")
                .read(&target.address(&space))
                .expect("read Space binding"),
            Some(target.project_path())
        );
        let other = Client::connect().await.expect("second client");
        let version = bar.read_with(cx, |bar, _| bar.layout_version);
        open_tab_menu(&mut visual, "TAB-herdr-tab-0");
        click_menu_item(&mut visual, "MENU_ITEM-Rename Tab");
        visual.dispatch_action(menu::Confirm);
        assert!(bar.read_with(cx, |bar, _| bar.rename.is_none()
            && !bar.editing
            && bar.layout_version == version));
        open_tab_menu(&mut visual, "TAB-herdr-tab-0");
        click_menu_item(&mut visual, "MENU_ITEM-Rename Tab");
        visual.simulate_input("My shell");
        visual.dispatch_action(menu::Confirm);
        wait(cx, |bar, _| {
            !bar.editing
                && bar
                    .space
                    .as_ref()
                    .and_then(|space| space.tabs.first())
                    .is_some_and(|tab| tab.name == "My shell")
        })
        .await;
        open_tab_menu(&mut visual, "TAB-herdr-tab-0");
        click_menu_item(&mut visual, "MENU_ITEM-Rename Tab");
        visual.dispatch_action(editor::actions::Backspace);
        visual.dispatch_action(menu::Confirm);
        wait(cx, |bar, _| {
            !bar.editing
                && bar
                    .space
                    .as_ref()
                    .and_then(|space| space.tabs.first())
                    .is_some_and(|tab| tab.name.is_empty())
        })
        .await;
        target
            .change(
                &other,
                &space,
                Change::Rename {
                    tab: tab.clone(),
                    name: "Other client".into(),
                },
            )
            .await
            .expect("rename");
        wait(cx, |bar, _| {
            bar.space
                .as_ref()
                .is_some_and(|space| space.tabs[0].name == "Other client")
        })
        .await;
        window
            .update(cx, |multi, window, cx| {
                let workspace = multi.workspace();
                let pane = workspace.read(cx).active_pane().clone();
                let editor = cx.new(|cx| Editor::single_line(window, cx));
                pane.update(cx, |pane, cx| {
                    pane.add_item(Box::new(editor), true, true, None, window, cx);
                });
            })
            .expect("open editor");
        wait(cx, |bar, _| bar.active.is_none()).await;
        other
            .call(
                "terminal.send",
                json!({"terminal":address,"text":"echo zed-herdr-background"}),
            )
            .await
            .expect("write to isolated background terminal");
        wait(cx, |bar, cx| {
            bar.surfaces.values().any(|surface| {
                surface.read(cx).terminal_view().is_some_and(|view| {
                    view.read(cx)
                        .terminal()
                        .read(cx)
                        .get_content()
                        .contains("zed-herdr-background")
                })
            })
        })
        .await;
        window
            .update(cx, |multi, window, cx| {
                let workspace = multi.workspace().read(cx);
                assert!(
                    workspace
                        .active_item(cx)
                        .expect("editor")
                        .item_focus_handle(cx)
                        .contains_focused(window, cx)
                );
                let entry = workspace
                    .center_tabs(cx)
                    .pop()
                    .expect("terminal in switcher");
                assert_eq!(entry.title.as_ref(), "Other client");
                let latest = workspace
                    .active_pane()
                    .read(cx)
                    .activation_history()
                    .last()
                    .expect("editor history");
                assert!(entry.timestamp.expect("terminal history") < latest.timestamp);
                (entry.activate)(window, cx);
            })
            .expect("return to terminal");
        let assert_terminal_focus = |cx: &mut TestAppContext| {
            window
                .update(cx, |_, window, cx| {
                    let active = bar.read(cx).active.as_ref().expect("restored terminal");
                    assert_eq!(active.address, address);
                    let surface = active.surface.upgrade().expect("active surface");
                    let view = surface.read(cx).terminal_view().expect("immediate reuse");
                    assert_eq!(view.entity_id(), original_view.entity_id());
                    assert!(active.focus.contains_focused(window, cx));
                })
                .expect("window");
        };
        assert_terminal_focus(cx);
        let open_target = workspace::path_link::OpenTarget::Path(
            util::paths::PathWithPosition {
                path: document,
                row: Some(80),
                column: Some(2),
            },
            false,
            workspace::path_link::OpenTargetFoundBy::BackgroundPathResolution,
        );
        let opened = window
            .update(cx, |multi, window, cx| {
                multi.workspace().update(cx, |_, cx| {
                    cx.spawn_in(window, async move |workspace, cx| {
                        editor::items::open_resolved_target(&workspace, &open_target, cx).await
                    })
                })
            })
            .expect("window")
            .await
            .expect("open link");
        assert!(opened);
        wait(cx, |bar, _| bar.active.is_none()).await;
        let pane = window
            .read_with(cx, |multi, cx| {
                multi.workspace().read(cx).active_pane().clone()
            })
            .expect("pane");
        let linked = pane.read_with(cx, |pane, _| {
            assert_eq!(pane.items_len(), 2);
            pane.active_item().expect("linked document").item_id()
        });
        let navigate = |direction, cx: &mut TestAppContext| {
            let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
            let button = gpui::MouseButton::Navigate(direction);
            let position = gpui::point(px(150.), px(150.));
            visual.simulate_mouse_down(position, button, gpui::Modifiers::default());
            visual.simulate_mouse_up(position, button, gpui::Modifiers::default());
        };
        navigate(gpui::NavigationDirection::Back, cx);
        assert_terminal_focus(cx);
        navigate(gpui::NavigationDirection::Forward, cx);
        wait(cx, |bar, _| bar.active.is_none()).await;
        window
            .update(cx, |_, window, cx| {
                pane.update(cx, |pane, cx| {
                    assert_eq!(
                        pane.active_item().expect("returned document").item_id(),
                        linked
                    );
                    pane.close_active_item(&workspace::CloseActiveItem::default(), window, cx)
                })
            })
            .expect("window")
            .await
            .expect("close linked document");
        assert_terminal_focus(cx);
        assert_eq!(pane.read_with(cx, |pane, _| pane.items_len()), 1);

        let version = bar.read_with(cx, |bar, _| bar.layout_version);
        let second = target
            .create(&other, Some(&space), version)
            .await
            .expect("second tab");
        wait(cx, |bar, _| {
            bar.space
                .as_ref()
                .is_some_and(|space| space.tabs.len() == 2)
        })
        .await;
        assert_eq!(bar.read_with(cx, |bar, _| bar.surfaces.len()), 1);
        let select = |id: &str, cx: &mut TestAppContext| {
            window
                .update(cx, |_, window, cx| {
                    bar.update(cx, |bar, cx| bar.select(id.to_owned(), false, window, cx));
                })
                .expect("select tab");
        };
        select(&second, cx);
        wait(cx, connected).await;
        let (second_address, second_surface) = bar.read_with(cx, |bar, _| {
            let active = bar.active.as_ref().expect("second session");
            assert_eq!(active.tab, second);
            (active.address.clone(), active.surface.clone())
        });
        for _ in 0..3 {
            select(&tab, cx);
            assert_terminal_focus(cx);
            select(&second, cx);
            assert!(bar.read_with(cx, |bar, cx| connected(bar, cx)
                && bar.active.as_ref().is_some_and(
                    |active| active.surface.entity_id() == second_surface.entity_id()
                )));
        }
        let report = if cfg!(windows) {
            r#"[Console]::Write("$([char]27)]7501;state=working:app=pi$([char]7)$([char]27)]7501;state=done:app=pi$([char]7)")"#
        } else {
            r#"sh -c 'printf "\033]7501;state=working:app=pi\007\033]7501;state=done:app=pi\007"; read answer'"#
        };
        other
            .call("terminal.send", json!({"terminal":address,"text":report}))
            .await
            .expect("report a completed agent turn in the isolated shell");
        let unread = |bar: &Bar, cx: &App| {
            bar.pending_seen.is_empty()
                && bar
                    .connection
                    .read(cx)
                    .records
                    .values()
                    .any(|record| agent_status(record, None) == Some(AgentStatus::Unread))
        };
        let read = |bar: &Bar, cx: &App| {
            bar.pending_seen.is_empty()
                && bar.connection.read(cx).records.values().any(|record| {
                    agent_status(record, None) == Some(AgentStatus::Done)
                        && record["turn"].as_u64().is_some_and(|turn| turn > 0)
                })
        };
        wait(cx, unread).await;
        open_tab_menu(&mut visual, "TAB-herdr-tab-0");
        click_menu_item(&mut visual, "MENU_ITEM-Mark as Read");
        wait(cx, read).await;
        assert!(bar.read_with(cx, |bar, _| {
            bar.active
                .as_ref()
                .is_some_and(|active| active.tab == second)
        }));
        select(&tab, cx);
        assert_terminal_focus(cx);
        open_tab_menu(&mut visual, "TAB-herdr-tab-0");
        click_menu_item(&mut visual, "MENU_ITEM-Mark as Unread");
        wait(cx, unread).await;
        assert_terminal_focus(cx);
        let shared = other
            .call("terminal.get", json!({"terminal":address}))
            .await
            .expect("read shared status");
        assert_eq!(agent_status(&shared, None), Some(AgentStatus::Unread));
        select(&second, cx);
        assert!(bar.read_with(cx, unread));
        select(&tab, cx);
        wait(cx, read).await;
        assert_terminal_focus(cx);
        target
            .change(
                &other,
                &space,
                Change::Close {
                    tab: second,
                    address: second_address,
                },
            )
            .await
            .expect("close background tab");
        wait(cx, |bar, _| bar.surfaces.len() == 1).await;
        assert!(second_surface.upgrade().is_none());
        assert_terminal_focus(cx);
        let connection = bar.read_with(cx, |bar, _| bar.connection.downgrade());
        cx.update(|cx| {
            settings::update_settings_file_with_completion(params.fs.clone(), cx, |content, _| {
                let settings = content.herdr.get_or_insert_default();
                settings.min_tab_width = Some(160);
                settings.max_tab_width = Some(160);
            })
        })
        .await
        .expect("settings write completed")
        .expect("save custom tab widths");
        cx.run_until_parked();
        assert_eq!(
            visual
                .debug_bounds("TAB-herdr-tab-0")
                .expect("resized")
                .size
                .width,
            px(160.)
        );
        assert_terminal_focus(cx);
        assert!(connection.upgrade().is_some());
        drop(bar);
        visual.dispatch_action(Toggle);
        cx.run_until_parked();
        visual.update(|window, cx| {
            assert!(!HerdrSettings::get_global(cx).enabled);
            assert!(window.is_action_available(&Toggle, cx));
            assert!(!window.is_action_available(&NewTerminal, cx));
        });
        assert!(visual.debug_bounds("herdr-session-bar").is_none());
        assert!(original_view.upgrade().is_none());
        assert!(connection.upgrade().is_none());
        assert!(pane.read_with(cx, |pane, _| pane.alternate_content().is_none()));
        other
            .call("terminal.get", json!({"terminal":address}))
            .await
            .expect("disable must keep the shared process");
        visual.dispatch_action(Toggle);
        let bar = wait(cx, |bar, _| bar.space.is_some()).await;
        assert_eq!(
            bar.read_with(cx, |bar, _| bar
                .tab(&tab)
                .and_then(|tab| tab.addresses.first())
                .cloned()),
            Some(address.clone())
        );
        assert!(bar.read_with(cx, |bar, _| bar.surfaces.is_empty()));
        visual.update(|window, cx| {
            assert!(window.is_action_available(&NewTerminal, cx));
            let settings = HerdrSettings::get_global(cx);
            assert_eq!((settings.min_tab_width, settings.max_tab_width), (160, 160));
        });
        target
            .change(&other, &space, Change::Close { tab, address })
            .await
            .expect("close");
        wait(cx, |bar, _| bar.space.is_none() && bar.active.is_none()).await;
        assert!(bar.read_with(cx, |bar, _| bar.surfaces.is_empty()));
        assert!(original_view.upgrade().is_none());
    }
}
