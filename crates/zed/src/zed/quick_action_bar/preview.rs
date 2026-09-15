use editor::{Editor, MultiBuffer};
use gpui::{AnyElement, Entity, Modifiers};
use markdown_preview::markdown_preview_view::MarkdownPreviewView;
use svg_preview::svg_preview_view::SvgPreviewView;
use tabular_data_preview::TabularDataPreviewPane;
use ui::{Tooltip, prelude::*, text_for_keystroke};

use super::QuickActionBar;

enum PreviewTarget {
    Markdown(Entity<Editor>),
    Svg(Entity<MultiBuffer>),
    TabularData(Entity<Editor>),
}

impl QuickActionBar {
    pub fn render_preview_button(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        // Resolve against this toolbar's own pane item rather than the
        // workspace's focused item, so each pane's button reflects and
        // targets the content of the pane it belongs to.
        let active_item = self.active_item.as_ref()?;
        let editor = active_item.act_as::<Editor>(cx);

        let preview_target = if let Some(editor) = &editor
            && MarkdownPreviewView::is_markdown_file(editor, cx)
        {
            PreviewTarget::Markdown(editor.clone())
        } else if let Some(buffer) = active_item.act_as::<MultiBuffer>(cx)
            && SvgPreviewView::is_svg_file(&buffer, cx)
        {
            PreviewTarget::Svg(buffer)
        } else if let Some(editor) = editor
            && TabularDataPreviewPane::is_tabular_data_file(&editor, cx)
        {
            PreviewTarget::TabularData(editor)
        } else {
            return None;
        };

        let (button_id, tooltip_text, open_action_for_tooltip) = match &preview_target {
            PreviewTarget::Markdown(_) => (
                "toggle-markdown-preview",
                "Preview Markdown",
                &markdown_preview::OpenPreview as &dyn gpui::Action,
            ),
            PreviewTarget::Svg(_) => (
                "toggle-svg-preview",
                "Preview SVG",
                &svg_preview::OpenPreview as &dyn gpui::Action,
            ),
            PreviewTarget::TabularData(_) => (
                "toggle-tabular-preview",
                "Preview Tabular Data",
                &tabular_data_preview::OpenPreview as &dyn gpui::Action,
            ),
        };

        let split_tooltip = if matches!(&preview_target, PreviewTarget::Markdown(_)) {
            "to toggle preview inside this tab"
        } else {
            "to open in a split"
        };

        let alt_click = gpui::Keystroke {
            key: "click".into(),
            modifiers: Modifiers::alt(),
            ..Default::default()
        };

        let button = IconButton::new(button_id, IconName::Eye)
            .icon_size(IconSize::Small)
            .style(ButtonStyle::Subtle)
            .tooltip(move |_window, cx| {
                Tooltip::with_meta(
                    tooltip_text,
                    Some(open_action_for_tooltip),
                    format!(
                        "{} {split_tooltip}",
                        text_for_keystroke(&alt_click.modifiers, &alt_click.key, cx)
                    ),
                    cx,
                )
            })
            .on_click({
                let workspace_handle = self.workspace.clone();
                let active_item = active_item.boxed_clone();
                move |_, window, cx| {
                    let Some(workspace) = workspace_handle.upgrade() else {
                        return;
                    };
                    workspace.update(cx, |workspace, cx| {
                        let Some(pane) = workspace.pane_for(active_item.as_ref()) else {
                            return;
                        };
                        let open_to_the_side = window.modifiers().alt;
                        match &preview_target {
                            PreviewTarget::Markdown(editor) => {
                                let editor = editor.clone();
                                if open_to_the_side {
                                    MarkdownPreviewView::toggle_embedded_preview(
                                        workspace, editor, pane, window, cx,
                                    );
                                } else {
                                    MarkdownPreviewView::open_preview_in_pane(
                                        workspace, editor, pane, window, cx,
                                    );
                                }
                            }
                            PreviewTarget::Svg(buffer) => {
                                let buffer = buffer.clone();
                                if open_to_the_side {
                                    SvgPreviewView::open_preview_to_the_side_of_pane(
                                        workspace, buffer, pane, window, cx,
                                    );
                                } else {
                                    SvgPreviewView::open_preview_in_pane(
                                        workspace, buffer, pane, window, cx,
                                    );
                                }
                            }
                            PreviewTarget::TabularData(editor) => {
                                let editor = editor.clone();
                                if open_to_the_side {
                                    TabularDataPreviewPane::open_preview_to_the_side_of_pane(
                                        workspace, editor, pane, window, cx,
                                    );
                                } else {
                                    TabularDataPreviewPane::open_preview_in_pane(
                                        editor, pane, window, cx,
                                    );
                                }
                            }
                        }
                    });
                }
            });

        Some(button.into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workspace::MultiWorkspace;

    #[gpui::test]
    async fn markdown_preview_button_only_embeds_on_alt_click(cx: &mut gpui::TestAppContext) {
        let app_state = crate::zed::tests::init_test(cx);
        cx.update(markdown_preview::init);
        let project = project::Project::test(app_state.fs.clone(), [], cx).await;
        let (root, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        cx.simulate_resize(gpui::size(px(1600.), px(900.)));
        let workspace = root.read_with(cx, |root, _| root.workspace().clone());
        let editor = workspace
            .update_in(cx, Editor::new_in_workspace)
            .await
            .expect("editor");
        editor.update_in(cx, |editor, window, cx| {
            editor
                .buffer()
                .read(cx)
                .as_singleton()
                .expect("buffer")
                .update(cx, |buffer, cx| {
                    buffer.set_language(Some(language::markdown_lang()), cx);
                });
            editor.set_text("# Markdown", window, cx);
        });
        cx.run_until_parked();
        let click = |modifiers, cx: &mut gpui::VisualTestContext| {
            cx.refresh().expect("render toolbar");
            let button = cx.debug_bounds("ICON-Eye").expect("preview button");
            cx.simulate_click(button.center(), modifiers);
            cx.run_until_parked();
        };
        let width = |cx: &gpui::VisualTestContext| {
            editor.read_with(cx, |editor, _| {
                editor.last_bounds().expect("editor bounds").size.width
            })
        };
        let full = width(cx);
        click(Modifiers::alt(), cx);
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(workspace.panes().len(), 1);
            assert_eq!(workspace.active_pane().read(cx).items_len(), 1);
            assert_eq!(workspace.active_item_as::<Editor>(cx), Some(editor.clone()));
        });
        assert!((width(cx) - full * 0.5).abs() <= px(1.));
        click(Modifiers::alt(), cx);
        assert_eq!(width(cx), full);
        click(Modifiers::none(), cx);
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(workspace.panes().len(), 1);
            assert_eq!(workspace.active_pane().read(cx).items_len(), 2);
            assert!(
                workspace
                    .active_item_as::<MarkdownPreviewView>(cx)
                    .is_some()
            );
        });
    }
}
