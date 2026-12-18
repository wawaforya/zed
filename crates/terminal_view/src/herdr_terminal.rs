use crate::{TerminalView, herdr_bar::Bar, herdr_connection::Connection};
use gpui::{
    App, AppContext as _, Bounds, Context, Entity, FocusHandle, Focusable, Render, Task,
    WeakEntity, Window, div, px, size,
};
use herdr::{Stream, Target};
use settings::Settings;
use std::{sync::Arc, time::Duration};
use terminal::{
    ExternalEvent, TerminalBounds, TerminalBuilder, terminal_settings::TerminalSettings,
};
use ui::prelude::*;
use util::ResultExt;
use workspace::{CloseActiveItem, Workspace};

pub(super) fn dimensions(bounds: TerminalBounds) -> (u16, u16) {
    (
        bounds.num_columns().clamp(2, 4096) as u16,
        bounds.num_lines().clamp(2, 4096) as u16,
    )
}

pub(super) fn forward(stream: &Stream, event: ExternalEvent<'_>) {
    match event {
        ExternalEvent::Input(bytes) => stream.input(bytes, false),
        ExternalEvent::Reply(bytes) => stream.input(bytes, true),
        ExternalEvent::Resize(bounds) => {
            let (cols, rows) = dimensions(bounds);
            stream.resize(cols, rows)
        }
        ExternalEvent::Focus(focused) => stream.focus(focused),
    }
    .log_err();
}

pub(super) struct Surface {
    bar: WeakEntity<Bar>,
    focus: FocusHandle,
    view: Option<Entity<TerminalView>>,
    message: String,
    _reader: Task<()>,
    _directory: gpui::Subscription,
}

impl Surface {
    #[cfg(test)]
    pub fn terminal_view(&self) -> Option<&Entity<TerminalView>> {
        self.view.as_ref()
    }

    pub fn new(
        bar: WeakEntity<Bar>,
        workspace: WeakEntity<Workspace>,
        project: &Entity<project::Project>,
        connection: Entity<Connection>,
        address: String,
        target: Target,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let path_style = project.read(cx).path_style(cx);
        let project = project.downgrade();
        let focus = cx.focus_handle();
        let directory = cx.observe(&connection, {
            let address = address.clone();
            move |this, connection, cx| {
                if let Some(view) = &this.view
                    && let Some(path) = connection.read(cx).directory(&address)
                {
                    let path = path.to_owned();
                    let terminal = view.read(cx).terminal().clone();
                    terminal.update(cx, |terminal, _| terminal.set_external_directory(&path));
                }
            }
        });
        let owner = bar.clone();
        let reader = cx.spawn_in(window, async move |this, cx| {
            let mut resumed = false;
            loop {
                let result: anyhow::Result<()> = async {
                    // Decode the first paint at the existing grid size. TerminalView will
                    // report its actual cell metrics on the first layout pass.
                    let (bounds, cwd) = connection.read_with(cx, |connection, _| {
                        let grid = connection.records.get(&address);
                        let cells = |key: &str, fallback: u64| {
                            grid.and_then(|record| record[key].as_u64())
                                .unwrap_or(fallback)
                                .clamp(2, 4096) as f32
                        };
                        let bounds = TerminalBounds::new(
                            px(16.),
                            px(8.),
                            Bounds::new(
                                Default::default(),
                                size(px(cells("cols", 100) * 8.), px(cells("rows", 30) * 16.)),
                            ),
                        );
                        let cwd = connection
                            .directory(&address)
                            .map(ToOwned::to_owned)
                            .unwrap_or_else(|| target.folder.clone().into());
                        (bounds, cwd)
                    });
                    let (cols, rows) = dimensions(bounds);
                    let client = owner.read_with(cx, |bar, cx| bar.client_for(&target, cx))??;
                    let stream = Arc::new(client.attach(&address, cols, rows, resumed).await?);
                    resumed = true;
                    let terminal = this.update_in(cx, |this, window, cx| {
                        let settings = TerminalSettings::get_global(cx).clone();
                        let terminal = cx.new({
                            let stream = stream.clone();
                            |cx| {
                                TerminalBuilder::new_display_only_with_bounds(
                                    settings.cursor_shape,
                                    settings.alternate_scroll,
                                    settings.max_scroll_history_lines,
                                    window.window_handle().window_id().as_u64(),
                                    cx.background_executor(),
                                    path_style,
                                    bounds,
                                )
                                .with_external_transport(
                                    cwd,
                                    target.machine.is_some(),
                                    settings.path_hyperlink_regexes,
                                    Duration::from_millis(settings.path_hyperlink_timeout_ms),
                                    move |event| forward(&stream, event),
                                )
                                .subscribe(cx)
                            }
                        });
                        let view = cx.new(|cx| {
                            let mut view = TerminalView::new(
                                terminal.clone(),
                                workspace.clone(),
                                None,
                                project.clone(),
                                window,
                                cx,
                            );
                            view.center_grid = true;
                            view.set_show_workspace_actions(false, cx);
                            view
                        });
                        if this.focus.contains_focused(window, cx) {
                            view.focus_handle(cx).focus(window, cx);
                        }
                        this.view = Some(view);
                        cx.notify();
                        terminal
                    })?;
                    loop {
                        let bytes = stream.read().await?;
                        terminal.update(cx, |terminal, cx| terminal.write_raw_output(&bytes, cx));
                    }
                }
                .await;
                if let Err(error) = result
                    && this
                        .update_in(cx, |this, window, cx| {
                            if this.focus.contains_focused(window, cx) {
                                this.focus.focus(window, cx);
                            }
                            this.view = None;
                            this.message = format!("{error:#} · Reconnecting…");
                            cx.notify();
                        })
                        .is_err()
                {
                    break;
                }
                cx.background_executor().timer(Duration::from_secs(3)).await;
            }
        });
        Self {
            bar,
            focus,
            view: None,
            message: "Connecting to Herdr…".into(),
            _reader: reader,
            _directory: directory,
        }
    }
}

impl Focusable for Surface {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for Surface {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(view) = &self.view
            && self.focus.is_focused(window)
        {
            view.focus_handle(cx).focus(window, cx);
        }
        if self.view.is_some() && self.focus.contains_focused(window, cx) {
            let bar = self.bar.clone();
            cx.defer_in(window, move |_, window, cx| {
                bar.update(cx, |bar, cx| bar.mark_seen(window, cx))
                    .log_err();
            });
        }
        div()
            .size_full()
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &CloseActiveItem, window, cx| {
                this.bar
                    .update(cx, |bar, cx| bar.close_active(window, cx))
                    .log_err();
            }))
            .map(|content| match &self.view {
                Some(view) => content.child(view.clone()),
                None => content
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(Label::new(self.message.clone())),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Context as _, Result, bail};
    use gpui::{Bounds, TestAppContext, px, size};
    use herdr::Client;
    use serde_json::json;
    use std::{sync::Arc, time::Duration};
    use terminal::{
        TerminalBuilder,
        terminal_settings::{AlternateScroll, CursorShape},
    };
    use util::paths::PathStyle;

    #[gpui::test]
    #[ignore = "Requires a local hc and HERDR_TEST_MACHINE naming a Linux machine"]
    fn live_herdr_transport(cx: &mut TestAppContext) {
        // smol::block_on does not advance the GPUI test clock while waiting for the real PTY.
        let dispatcher = Arc::new(gpui::ThreadedDispatcher::new());
        let executor = gpui::ForegroundExecutor::new(dispatcher).background_executor();
        smol::block_on(async {
            let machine = std::env::var("HERDR_TEST_MACHINE")?;
            let client = Client::connect().await?;
            let (_events, _) = client.subscribe().await?;
            for on in [None, Some(machine.as_str())] {
                let doc = client
                    .call("doc.get", json!({"name":"herdr-app", "on":on}))
                    .await?;
                assert!(doc["version"].is_u64());
                let windows = cfg!(windows) && on.is_none();
                let (argv, command) = if windows {
                    (vec!["cmd.exe", "/d", "/q"], "echo %ZED_HC_PROBE%\r")
                } else {
                    (vec!["/bin/sh"], "echo $ZED_HC_PROBE\r")
                };
                let record = client
                    .call(
                        "terminal.run",
                        json!({"argv":argv,"on":on,"env":{"ZED_HC_PROBE":"zed-hc-live-verified"}}),
                    )
                    .await?;
                let address = record["address"].as_str().context("No terminal address")?;
                let check = async {
                    for reconnect in [false, true] {
                        let stream = Arc::new(client.attach(address, 100, 30, reconnect).await?);
                        let terminal = cx.new({
                            let stream = stream.clone();
                            move |cx| {
                                TerminalBuilder::new_display_only_with_bounds(
                                    CursorShape::default(),
                                    AlternateScroll::On,
                                    None,
                                    0,
                                    cx.background_executor(),
                                    if on.is_some() {
                                        PathStyle::Unix
                                    } else {
                                        PathStyle::local()
                                    },
                                    TerminalBounds::new(
                                        px(16.),
                                        px(8.),
                                        Bounds::new(Default::default(), size(px(800.), px(480.))),
                                    ),
                                )
                                .with_external_transport(
                                    Default::default(),
                                    on.is_some(),
                                    Vec::new(),
                                    Duration::ZERO,
                                    move |event| forward(&stream, event),
                                )
                                .subscribe(cx)
                            }
                        });
                        terminal.update(cx, |terminal, _| {
                            terminal.focus_in();
                            if !reconnect {
                                terminal.input(command.as_bytes());
                            }
                        });
                        loop {
                            let bytes = stream.read().await?;
                            if terminal.update(cx, |terminal, cx| {
                                terminal.write_raw_output(&bytes, cx);
                                terminal.get_content().contains("zed-hc-live-verified")
                            }) {
                                break;
                            }
                        }
                        terminal.update(cx, |terminal, _| terminal.focus_out());
                        eprintln!("{on:?}: verified input and paint (reconnect={reconnect})");
                    }
                    anyhow::Ok(())
                };
                let result = smol::future::race(check, async {
                    executor.timer(Duration::from_secs(20)).await;
                    bail!("No probe output from {on:?}")
                })
                .await;
                client
                    .call("terminal.kill", json!({"terminal":address}))
                    .await?;
                result?;
            }
            Result::<()>::Ok(())
        })
        .expect("live hc verification failed");
    }
}
