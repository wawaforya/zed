mod preview;
mod repl_menu;

use agent_settings::AgentSettings;
use editor::actions::{
    AddSelectionAbove, AddSelectionBelow, CodeActionSource, DuplicateLineDown, GoToDiagnostic,
    GoToHunk, GoToPreviousDiagnostic, GoToPreviousHunk, MoveLineDown, MoveLineUp, SelectAll,
    SelectLargerSyntaxNode, SelectNext, SelectSmallerSyntaxNode, ToggleCodeActions,
    ToggleDiagnostics, ToggleGoToLine, ToggleInlineDiagnostics,
};
use editor::code_context_menus::{CodeContextMenu, ContextMenuOrigin};
use editor::{Editor, EditorSettings};
use gpui::{
    Action, Anchor, ClickEvent, Context, ElementId, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement, ParentElement, Render, Styled, Subscription, WeakEntity, Window, anchored,
    deferred,
};
use project::{
    DisableAiSettings,
    project_settings::{DiagnosticSeverity, ProjectSettings},
};
use search::{BufferSearchBar, buffer_search};
use settings::{GitDiffBaseSetting, Settings, SettingsStore, update_settings_file};
use ui::{
    ButtonStyle, ContextMenu, ContextMenuEntry, DocumentationSide, IconButton, IconName, IconSize,
    PopoverMenu, PopoverMenuHandle, Tooltip, prelude::*,
};
use vim_mode_setting::{HelixModeSetting, VimModeSetting};
use workspace::item::ItemBufferKind;
use workspace::{
    ToolbarItemEvent, ToolbarItemLocation, ToolbarItemView, Workspace, item::ItemHandle,
};
use zed_actions::{agent::AddSelectionToThread, assistant::InlineAssist, outline::ToggleOutline};

const MAX_CODE_ACTION_MENU_LINES: u32 = 16;

#[derive(Default, PartialEq)]
struct EditorToolbarState {
    inlay_hints_enabled: bool,
    supports_inlay_hints: bool,
    supports_semantic_tokens: bool,
    has_folds: bool,
}

impl EditorToolbarState {
    fn read(editor: &mut Editor, cx: &mut Context<Editor>) -> Self {
        Self {
            inlay_hints_enabled: editor.inlay_hints_enabled(),
            supports_inlay_hints: editor.supports_inlay_hints(cx),
            supports_semantic_tokens: editor.supports_semantic_tokens(cx),
            has_folds: if editor.buffer().read(cx).is_singleton() {
                editor.display_snapshot(cx).fold_snapshot().has_folds()
            } else {
                editor.has_any_buffer_folded(cx)
            },
        }
    }
}

pub struct QuickActionBar {
    _editor_subscription: Option<Subscription>,
    editor_state: EditorToolbarState,
    _ai_settings_subscription: Subscription,
    active_item: Option<Box<dyn ItemHandle>>,
    buffer_search_bar: Entity<BufferSearchBar>,
    show: bool,
    toggle_selections_handle: PopoverMenuHandle<ContextMenu>,
    toggle_settings_handle: PopoverMenuHandle<ContextMenu>,
    workspace: WeakEntity<Workspace>,
}

impl QuickActionBar {
    pub fn new(
        buffer_search_bar: Entity<BufferSearchBar>,
        workspace: &Workspace,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut was_agent_enabled = AgentSettings::get_global(cx).enabled(cx);
        let mut was_agent_button = AgentSettings::get_global(cx).button;

        let ai_settings_subscription = cx.observe_global::<SettingsStore>(move |_, cx| {
            let agent_settings = AgentSettings::get_global(cx);
            let is_agent_enabled = agent_settings.enabled(cx);

            if was_agent_enabled != is_agent_enabled || was_agent_button != agent_settings.button {
                was_agent_enabled = is_agent_enabled;
                was_agent_button = agent_settings.button;
                cx.notify();
            }
        });

        let mut this = Self {
            _editor_subscription: None,
            editor_state: EditorToolbarState::default(),
            _ai_settings_subscription: ai_settings_subscription,
            active_item: None,
            buffer_search_bar,
            show: true,
            toggle_selections_handle: Default::default(),
            toggle_settings_handle: Default::default(),
            workspace: workspace.weak_handle(),
        };
        this.apply_settings(cx);
        cx.observe_global::<SettingsStore>(|this, cx| this.apply_settings(cx))
            .detach();
        this
    }

    fn active_editor(&self) -> Option<Entity<Editor>> {
        self.active_item
            .as_ref()
            .and_then(|item| item.downcast::<Editor>())
    }

    fn apply_settings(&mut self, cx: &mut Context<Self>) {
        let new_show = EditorSettings::get_global(cx).toolbar.quick_actions;
        if new_show != self.show {
            self.show = new_show;
            cx.emit(ToolbarItemEvent::ChangeLocation(
                self.get_toolbar_item_location(),
            ));
        }
    }

    fn get_toolbar_item_location(&self) -> ToolbarItemLocation {
        if self.show && self.active_editor().is_some() {
            ToolbarItemLocation::PrimaryRight
        } else {
            ToolbarItemLocation::Hidden
        }
    }
}

impl Render for QuickActionBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(editor) = self.active_editor() else {
            return div().id("empty quick action bar");
        };

        let supports_inlay_hints = editor.update(cx, |editor, cx| editor.supports_inlay_hints(cx));
        let supports_semantic_tokens =
            editor.update(cx, |editor, cx| editor.supports_semantic_tokens(cx));
        let supports_code_lens = editor.update(cx, |editor, cx| editor.supports_code_lens(cx));
        let editor_value = editor.read(cx);
        let selection_menu_enabled = editor_value.selection_menu_enabled(cx);
        let inlay_hints_enabled = editor_value.inlay_hints_enabled();
        let inline_values_enabled = editor_value.inline_values_enabled();
        let semantic_highlights_enabled = editor_value.semantic_highlights_enabled();
        let code_lens_enabled = editor_value.code_lens_enabled();
        let is_full = editor_value.mode().is_full();
        let diagnostics_enabled = editor_value.diagnostics_enabled()
            && editor_value.diagnostics_max_severity != DiagnosticSeverity::Off;
        let supports_inline_diagnostics = editor_value.inline_diagnostics_enabled();
        let inline_diagnostics_enabled = editor_value.show_inline_diagnostics();
        let git_blame_inline_enabled = editor_value.git_blame_inline_enabled();
        let show_git_blame_gutter = editor_value.show_git_blame_gutter();
        let auto_signature_help_enabled = editor_value.auto_signature_help_enabled(cx);
        let show_line_numbers = editor_value.line_numbers_enabled(cx);
        let has_edit_prediction_provider = editor_value.edit_prediction_provider().is_some();
        let show_edit_predictions = editor_value.edit_predictions_enabled();
        let edit_predictions_enabled_at_cursor =
            editor_value.edit_predictions_enabled_at_cursor(cx);
        let supports_minimap = editor_value.supports_minimap(cx);
        let minimap_enabled = supports_minimap && editor_value.minimap().is_some();
        let has_available_code_actions = editor_value.has_available_code_actions_for_selection();
        let code_action_enabled = editor_value.code_actions_enabled_for_toolbar(cx);
        let focus_handle = editor_value.focus_handle(cx);

        let is_single_file = editor.buffer_kind(cx) == ItemBufferKind::Singleton;
        let open_file_diff = is_single_file.then(|| {
            IconButton::new("open file diff", IconName::Diff)
                .icon_size(IconSize::Small)
                .style(ButtonStyle::Subtle)
                .tooltip(|_, cx| {
                    Tooltip::with_meta("Open File Diff", None, "Unstaged changes only", cx)
                })
                .on_click(cx.listener(|this, _, window, cx| {
                    if let Some(workspace) = this.workspace.upgrade()
                        && let Some(editor) = this.active_editor()
                        && let Some(path) = editor.project_path(cx)
                    {
                        git_ui::open_unstaged_file_diff(&workspace, &path, window, cx);
                    }
                }))
        });

        let soft_wrap_button = {
            let editor = editor.clone();
            QuickActionBarButton::new(
                "toggle soft wrap",
                IconName::TextWrap,
                false,
                Box::new(editor::actions::ToggleSoftWrap),
                focus_handle.clone(),
                "Toggle Soft Wrap",
                move |_, window, cx| {
                    editor.update(cx, |editor, cx| {
                        editor.toggle_soft_wrap(&editor::actions::ToggleSoftWrap, window, cx)
                    });
                },
            )
        };

        let toggle_fold_button = {
            let editor = editor.clone();
            let (icon, label) = if self.editor_state.has_folds {
                (IconName::ExpandVertical, "Unfold All")
            } else {
                (IconName::FoldVertical, "Fold All")
            };
            QuickActionBarButton::new(
                "toggle fold all",
                icon,
                false,
                Box::new(editor::actions::ToggleFoldAll),
                focus_handle.clone(),
                label,
                move |_, window, cx| {
                    editor.update(cx, |editor, cx| {
                        editor.toggle_fold_all(&editor::actions::ToggleFoldAll, window, cx);
                    });
                },
            )
        };

        let run_current_file_button = is_single_file.then(|| {
            let action = tasks_ui::Spawn::ByName {
                task_name: "Run Current File".to_string(),
                reveal_target: None,
            };
            QuickActionBarButton::new(
                "run current file",
                IconName::PlayOutlined,
                false,
                Box::new(action.clone()),
                focus_handle.clone(),
                "Run Current File",
                move |_, window, cx| {
                    window.dispatch_action(Box::new(action.clone()), cx);
                },
            )
        });

        let search_button = is_single_file.then(|| {
            QuickActionBarButton::new(
                "toggle buffer search",
                search::SEARCH_ICON,
                !self.buffer_search_bar.read(cx).is_dismissed(),
                Box::new(buffer_search::Deploy::find()),
                focus_handle.clone(),
                "Buffer Search",
                {
                    let buffer_search_bar = self.buffer_search_bar.clone();
                    move |_, window, cx| {
                        buffer_search_bar.update(cx, |search_bar, cx| {
                            search_bar.toggle(&buffer_search::Deploy::find(), window, cx)
                        });
                    }
                },
            )
        });

        let assistant_button = QuickActionBarButton::new(
            "toggle inline assistant",
            IconName::ZedAssistant,
            false,
            Box::new(InlineAssist::default()),
            focus_handle,
            "Inline Assist",
            move |_, window, cx| {
                window.dispatch_action(Box::new(InlineAssist::default()), cx);
            },
        );

        let code_actions_dropdown = code_action_enabled.then(|| {
            let is_deployed = {
                let menu_ref = editor.read(cx).context_menu().borrow();
                let code_action_menu = menu_ref
                    .as_ref()
                    .filter(|menu| matches!(menu, CodeContextMenu::CodeActions(..)));
                code_action_menu
                    .as_ref()
                    .is_some_and(|menu| matches!(menu.origin(), ContextMenuOrigin::QuickActionBar))
            };
            let code_action_element = is_deployed
                .then(|| {
                    editor.update(cx, |editor, cx| {
                        editor.render_context_menu(MAX_CODE_ACTION_MENU_LINES, window, cx)
                    })
                })
                .flatten();
            v_flex()
                .child(
                    IconButton::new("toggle_code_actions_icon", IconName::BoltOutlined)
                        .icon_size(IconSize::Small)
                        .style(ButtonStyle::Subtle)
                        .disabled(!has_available_code_actions)
                        .toggle_state(is_deployed)
                        .when(!is_deployed, |this| {
                            this.when(has_available_code_actions, |this| {
                                this.tooltip(Tooltip::for_action_title(
                                    "Code Actions",
                                    &ToggleCodeActions::default(),
                                ))
                            })
                            .when(
                                !has_available_code_actions,
                                |this| {
                                    this.tooltip(Tooltip::for_action_title(
                                        "No Code Actions Available",
                                        &ToggleCodeActions::default(),
                                    ))
                                },
                            )
                        })
                        .on_click({
                            let editor = editor.clone();
                            move |_, window, cx| {
                                editor.update(cx, |editor, cx| {
                                    editor.toggle_code_actions(
                                        &ToggleCodeActions {
                                            deployed_from: Some(CodeActionSource::QuickActionBar),
                                            quick_launch: false,
                                        },
                                        window,
                                        cx,
                                    );
                                })
                            }
                        }),
                )
                .children(code_action_element.map(|menu| {
                    // Anchored uses its own layout origin; this zero-sized child pins that
                    // origin to the button's bottom-right corner.
                    div()
                        .absolute()
                        .top_full()
                        .right_0()
                        .size_0()
                        .child(deferred(
                            anchored()
                                .anchor(Anchor::TopRight)
                                .snap_to_window_with_margin(px(8.))
                                .child(menu),
                        ))
                }))
        });

        let editor_selections_dropdown = selection_menu_enabled.then(|| {
            let has_diff_hunks = editor
                .read(cx)
                .buffer()
                .read(cx)
                .snapshot(cx)
                .has_diff_hunks();
            let has_selection = editor.update(cx, |editor, cx| {
                editor.has_non_empty_selection(&editor.display_snapshot(cx))
            });

            let focus = editor.focus_handle(cx);

            let disable_ai = DisableAiSettings::get_global(cx).disable_ai;

            PopoverMenu::new("editor-selections-dropdown")
                .trigger_with_tooltip(
                    IconButton::new("toggle_editor_selections_icon", IconName::CursorIBeam)
                        .icon_size(IconSize::Small)
                        .style(ButtonStyle::Subtle)
                        .toggle_state(self.toggle_selections_handle.is_deployed()),
                    Tooltip::text("Selection Controls"),
                )
                .with_handle(self.toggle_selections_handle.clone())
                .anchor(Anchor::TopRight)
                .menu(move |window, cx| {
                    let focus = focus.clone();
                    let menu = ContextMenu::build(window, cx, move |menu, _, _| {
                        menu.context(focus.clone())
                            .action("Select All", Box::new(SelectAll))
                            .action(
                                "Select Next Occurrence",
                                Box::new(SelectNext {
                                    replace_newest: false,
                                }),
                            )
                            .action("Expand Selection", Box::new(SelectLargerSyntaxNode))
                            .action("Shrink Selection", Box::new(SelectSmallerSyntaxNode))
                            .action(
                                "Add Cursor Above",
                                Box::new(AddSelectionAbove {
                                    skip_soft_wrap: true,
                                }),
                            )
                            .action(
                                "Add Cursor Below",
                                Box::new(AddSelectionBelow {
                                    skip_soft_wrap: true,
                                }),
                            )
                            .when(!disable_ai, |this| {
                                this.separator().action_disabled_when(
                                    !has_selection,
                                    "Add to Agent Thread",
                                    Box::new(AddSelectionToThread),
                                )
                            })
                            .separator()
                            .action("Go to Symbol", Box::new(ToggleOutline))
                            .action("Go to Line/Column", Box::new(ToggleGoToLine))
                            .separator()
                            .action("Next Problem", Box::new(GoToDiagnostic::default()))
                            .action(
                                "Previous Problem",
                                Box::new(GoToPreviousDiagnostic::default()),
                            )
                            .separator()
                            .action_disabled_when(!has_diff_hunks, "Next Hunk", Box::new(GoToHunk))
                            .action_disabled_when(
                                !has_diff_hunks,
                                "Previous Hunk",
                                Box::new(GoToPreviousHunk),
                            )
                            .separator()
                            .action("Move Line Up", Box::new(MoveLineUp))
                            .action("Move Line Down", Box::new(MoveLineDown))
                            .action("Duplicate Selection", Box::new(DuplicateLineDown))
                    });
                    Some(menu)
                })
        });

        let editor_focus_handle = editor.focus_handle(cx);
        let editor = editor.downgrade();
        let editor_settings_dropdown = {
            let vim_mode_enabled = VimModeSetting::get_global(cx).0;
            let helix_mode_enabled = HelixModeSetting::get_global(cx).0;
            let diff_against_default_branch =
                ProjectSettings::get_global(cx).git.diff_base == GitDiffBaseSetting::DefaultBranch;
            let fs = self
                .workspace
                .upgrade()
                .map(|workspace| workspace.read(cx).app_state().fs.clone());

            PopoverMenu::new("editor-settings")
                .trigger_with_tooltip(
                    IconButton::new("toggle_editor_settings_icon", IconName::Filter)
                        .icon_size(IconSize::Small)
                        .toggle_state(self.toggle_settings_handle.is_deployed()),
                    Tooltip::text("Editor Controls"),
                )
                .anchor(Anchor::TopRight)
                .with_handle(self.toggle_settings_handle.clone())
                .menu(move |window, cx| {
                    let menu = ContextMenu::build(window, cx, {
                        let focus_handle = editor_focus_handle.clone();
                        |mut menu, _, _| {
                            menu = menu.context(focus_handle);

                            if supports_inlay_hints {
                                menu = menu.toggleable_entry(
                                    "Inlay Hints",
                                    inlay_hints_enabled,
                                    IconPosition::Start,
                                    Some(editor::actions::ToggleInlayHints.boxed_clone()),
                                    {
                                        let editor = editor.clone();
                                        move |window, cx| {
                                            editor
                                                .update(cx, |editor, cx| {
                                                    editor.toggle_inlay_hints(
                                                        &editor::actions::ToggleInlayHints,
                                                        window,
                                                        cx,
                                                    );
                                                })
                                                .ok();
                                        }
                                    },
                                );

                                menu = menu.toggleable_entry(
                                    "Inline Values",
                                    inline_values_enabled,
                                    IconPosition::Start,
                                    Some(editor::actions::ToggleInlineValues.boxed_clone()),
                                    {
                                        let editor = editor.clone();
                                        move |window, cx| {
                                            editor
                                                .update(cx, |editor, cx| {
                                                    editor.toggle_inline_values(
                                                        &editor::actions::ToggleInlineValues,
                                                        window,
                                                        cx,
                                                    );
                                                })
                                                .ok();
                                        }
                                    }
                                );
                            }

                            if supports_semantic_tokens {
                                menu = menu.toggleable_entry(
                                    "Semantic Highlights",
                                    semantic_highlights_enabled,
                                    IconPosition::Start,
                                    Some(editor::actions::ToggleSemanticHighlights.boxed_clone()),
                                    {
                                        let editor = editor.clone();
                                        move |window, cx| {
                                            editor
                                                .update(cx, |editor, cx| {
                                                    editor.toggle_semantic_highlights(
                                                        &editor::actions::ToggleSemanticHighlights,
                                                        window,
                                                        cx,
                                                    );
                                                })
                                                .ok();
                                        }
                                    },
                                );
                            }

                            if supports_code_lens {
                                menu = menu.toggleable_entry(
                                    "Code Lens",
                                    code_lens_enabled,
                                    IconPosition::Start,
                                    Some(editor::actions::ToggleCodeLens.boxed_clone()),
                                    {
                                        let editor = editor.clone();
                                        move |window, cx| {
                                            editor
                                                .update(cx, |editor, cx| {
                                                    editor.toggle_code_lens_action(
                                                        &editor::actions::ToggleCodeLens,
                                                        window,
                                                        cx,
                                                    );
                                                })
                                                .ok();
                                        }
                                    },
                                );
                            }

                            if supports_minimap {
                                menu = menu.toggleable_entry("Minimap", minimap_enabled, IconPosition::Start, Some(editor::actions::ToggleMinimap.boxed_clone()), {
                                    let editor = editor.clone();
                                    move |window, cx| {
                                        editor
                                            .update(cx, |editor, cx| {
                                                editor.toggle_minimap(
                                                    &editor::actions::ToggleMinimap,
                                                    window,
                                                    cx,
                                                );
                                            })
                                            .ok();
                                    }
                                },)
                            }

                            if has_edit_prediction_provider {
                                let mut edit_prediction_entry = ContextMenuEntry::new("Edit Predictions")
                                    .toggleable(IconPosition::Start, edit_predictions_enabled_at_cursor && show_edit_predictions)
                                    .disabled(!edit_predictions_enabled_at_cursor)
                                    .action(
                                        editor::actions::ToggleEditPrediction.boxed_clone(),
                                    ).handler({
                                        let editor = editor.clone();
                                        move |window, cx| {
                                            editor
                                                .update(cx, |editor, cx| {
                                                    editor.toggle_edit_predictions(
                                                        &editor::actions::ToggleEditPrediction,
                                                        window,
                                                        cx,
                                                    );
                                                })
                                                .ok();
                                        }
                                    });
                                if !edit_predictions_enabled_at_cursor {
                                    edit_prediction_entry = edit_prediction_entry.documentation_aside(DocumentationSide::Left, |_| {
                                        Label::new("You can't toggle edit predictions for this file as it is within the excluded files list.").into_any_element()
                                    });
                                }

                                menu = menu.item(edit_prediction_entry);
                            }

                            menu = menu.separator();

                            if is_full {
                                menu = menu.toggleable_entry(
                                    "Diagnostics",
                                    diagnostics_enabled,
                                    IconPosition::Start,
                                    Some(ToggleDiagnostics.boxed_clone()),
                                    {
                                        let editor = editor.clone();
                                        move |window, cx| {
                                            editor
                                                .update(cx, |editor, cx| {
                                                    editor.toggle_diagnostics(
                                                        &ToggleDiagnostics,
                                                        window,
                                                        cx,
                                                    );
                                                })
                                                .ok();
                                        }
                                    },
                                );

                                if supports_inline_diagnostics {
                                    let mut inline_diagnostics_item = ContextMenuEntry::new("Inline Diagnostics")
                                        .toggleable(IconPosition::Start, diagnostics_enabled && inline_diagnostics_enabled)
                                        .action(ToggleInlineDiagnostics.boxed_clone())
                                        .handler({
                                            let editor = editor.clone();
                                            move |window, cx| {
                                                editor
                                                    .update(cx, |editor, cx| {
                                                        editor.toggle_inline_diagnostics(
                                                            &ToggleInlineDiagnostics,
                                                            window,
                                                            cx,
                                                        );
                                                    })
                                                    .ok();
                                            }
                                        });
                                    if !diagnostics_enabled {
                                        inline_diagnostics_item = inline_diagnostics_item.disabled(true).documentation_aside(DocumentationSide::Left, |_|  Label::new("Inline diagnostics are not available until regular diagnostics are enabled.").into_any_element());
                                    }
                                    menu = menu.item(inline_diagnostics_item)
                                }

                                menu = menu.separator();
                            }

                            menu = menu.toggleable_entry(
                                "Line Numbers",
                                show_line_numbers,
                                IconPosition::Start,
                                Some(editor::actions::ToggleLineNumbers.boxed_clone()),
                                {
                                    let editor = editor.clone();
                                    move |window, cx| {
                                        editor
                                            .update(cx, |editor, cx| {
                                                editor.toggle_line_numbers(
                                                    &editor::actions::ToggleLineNumbers,
                                                    window,
                                                    cx,
                                                );
                                            })
                                            .ok();
                                    }
                                },
                            );

                            menu = menu.toggleable_entry(
                                "Selection Menu",
                                selection_menu_enabled,
                                IconPosition::Start,
                                Some(editor::actions::ToggleSelectionMenu.boxed_clone()),
                                {
                                    let editor = editor.clone();
                                    move |window, cx| {
                                        editor
                                            .update(cx, |editor, cx| {
                                                editor.toggle_selection_menu(
                                                    &editor::actions::ToggleSelectionMenu,
                                                    window,
                                                    cx,
                                                )
                                            })
                                            .ok();
                                    }
                                },
                            );

                            menu = menu.toggleable_entry(
                                "Auto Signature Help",
                                auto_signature_help_enabled,
                                IconPosition::Start,
                                Some(editor::actions::ToggleAutoSignatureHelp.boxed_clone()),
                                {
                                    let editor = editor.clone();
                                    move |window, cx| {
                                        editor
                                            .update(cx, |editor, cx| {
                                                editor.toggle_auto_signature_help_menu(
                                                    &editor::actions::ToggleAutoSignatureHelp,
                                                    window,
                                                    cx,
                                                );
                                            })
                                            .ok();
                                    }
                                },
                            );

                            menu = menu.separator();

                            menu = menu.toggleable_entry(
                                "Inline Git Blame",
                                git_blame_inline_enabled,
                                IconPosition::Start,
                                Some(editor::actions::ToggleGitBlameInline.boxed_clone()),
                                {
                                    let editor = editor.clone();
                                    move |window, cx| {
                                        editor
                                            .update(cx, |editor, cx| {
                                                editor.toggle_git_blame_inline(
                                                    &editor::actions::ToggleGitBlameInline,
                                                    window,
                                                    cx,
                                                )
                                            })
                                            .ok();
                                    }
                                },
                            );

                            menu = menu.toggleable_entry(
                                "Column Git Blame",
                                show_git_blame_gutter,
                                IconPosition::Start,
                                Some(git::Blame.boxed_clone()),
                                {
                                    let editor = editor.clone();
                                    move |window, cx| {
                                        editor
                                            .update(cx, |editor, cx| {
                                                editor.toggle_git_blame(
                                                    &git::Blame,
                                                    window,
                                                    cx,
                                                )
                                            })
                                            .ok();
                                    }
                                },
                            );

                            if let Some(fs) = fs.clone() {
                                menu = menu.toggleable_entry(
                                    "Diff Against Default Branch",
                                    diff_against_default_branch,
                                    IconPosition::Start,
                                    None,
                                    {
                                        move |_window, cx| {
                                            let diff_base = if diff_against_default_branch {
                                                GitDiffBaseSetting::Head
                                            } else {
                                                GitDiffBaseSetting::DefaultBranch
                                            };
                                            update_settings_file(fs.clone(), cx, move |settings, _| {
                                                settings.git.get_or_insert_default().diff_base =
                                                    Some(diff_base);
                                            });
                                        }
                                    },
                                );
                            }

                            menu = menu.separator();

                            menu = menu.toggleable_entry(
                                "Vim Mode",
                                vim_mode_enabled,
                                IconPosition::Start,
                                None,
                                {
                                    move |window, cx| {
                                        let new_value = !vim_mode_enabled;
                                        VimModeSetting::override_global(VimModeSetting(new_value), cx);
                                        HelixModeSetting::override_global(HelixModeSetting(false), cx);
                                        window.refresh();
                                    }
                                },
                            );
                            menu = menu.toggleable_entry(
                                "Helix Mode",
                                helix_mode_enabled,
                                IconPosition::Start,
                                None,
                                {
                                    move |window, cx| {
                                        let new_value = !helix_mode_enabled;
                                        HelixModeSetting::override_global(HelixModeSetting(new_value), cx);
                                        VimModeSetting::override_global(VimModeSetting(false), cx);
                                        window.refresh();
                                    }
                                }
                            );

                            menu
                        }
                    });
                    Some(menu)
                })
        };

        h_flex()
            .id("quick action bar")
            .gap(DynamicSpacing::Base01.rems(cx))
            .children(self.render_repl_menu(cx))
            .children(self.render_preview_button(cx))
            .children(open_file_diff)
            .child(soft_wrap_button)
            .child(toggle_fold_button)
            .children(run_current_file_button)
            .children(search_button)
            .when(
                AgentSettings::get_global(cx).enabled(cx) && AgentSettings::get_global(cx).button,
                |bar| bar.child(assistant_button),
            )
            .children(code_actions_dropdown)
            .children(editor_selections_dropdown)
            .child(editor_settings_dropdown)
    }
}

impl EventEmitter<ToolbarItemEvent> for QuickActionBar {}

#[derive(IntoElement)]
struct QuickActionBarButton {
    id: ElementId,
    icon: IconName,
    toggled: bool,
    action: Box<dyn Action>,
    focus_handle: FocusHandle,
    tooltip: SharedString,
    on_click: Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>,
}

impl QuickActionBarButton {
    fn new(
        id: impl Into<ElementId>,
        icon: IconName,
        toggled: bool,
        action: Box<dyn Action>,
        focus_handle: FocusHandle,
        tooltip: impl Into<SharedString>,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            icon,
            toggled,
            action,
            focus_handle,
            tooltip: tooltip.into(),
            on_click: Box::new(on_click),
        }
    }
}

impl RenderOnce for QuickActionBarButton {
    fn render(self, _window: &mut Window, _: &mut App) -> impl IntoElement {
        let tooltip = self.tooltip.clone();
        let action = self.action.boxed_clone();

        IconButton::new(self.id.clone(), self.icon)
            .icon_size(IconSize::Small)
            .style(ButtonStyle::Subtle)
            .toggle_state(self.toggled)
            .tooltip(move |_window, cx| {
                Tooltip::for_action_in(tooltip.clone(), &*action, &self.focus_handle, cx)
            })
            .on_click(move |event, window, cx| (self.on_click)(event, window, cx))
    }
}

impl ToolbarItemView for QuickActionBar {
    fn set_active_pane_item(
        &mut self,
        active_pane_item: Option<&dyn ItemHandle>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> ToolbarItemLocation {
        self.active_item = active_pane_item.map(ItemHandle::boxed_clone);
        self._editor_subscription = None;
        if let Some(editor) = self.active_editor() {
            self.editor_state = editor.update(cx, EditorToolbarState::read);
            self._editor_subscription = Some(cx.observe(&editor, |this, editor, cx| {
                let state = editor.update(cx, EditorToolbarState::read);
                if state != this.editor_state {
                    this.editor_state = state;
                    cx.notify();
                }
            }));
        }
        self.get_toolbar_item_location()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workspace::MultiWorkspace;

    #[gpui::test]
    async fn test_quick_action_bar_opens_only_unstaged_changes(cx: &mut gpui::TestAppContext) {
        use git::repository::RepoPath;
        use git::status::{StatusCode, TrackedStatus};
        use git_ui::solo_diff_view::SoloDiffView;
        use project::git_store::diff_buffer_list::DiffBase;
        use util::path;

        let app_state = crate::zed::tests::init_test(cx);
        let fs = app_state.fs.as_fake();
        fs.insert_tree(
            path!("/project"),
            serde_json::json!({
                ".git": {},
                "partial.rs": "working\n",
                "staged.rs": "reviewed\n",
                "unstaged.rs": "working\n",
            }),
        )
        .await;
        let status = |index_status, worktree_status| {
            TrackedStatus {
                index_status,
                worktree_status,
            }
            .into()
        };
        let modified = StatusCode::Modified;
        let unchanged = StatusCode::Unmodified;
        fs.set_status_for_repo(
            path!("/project/.git").as_ref(),
            &[
                ("partial.rs", status(modified, modified)),
                ("staged.rs", status(modified, unchanged)),
                ("unstaged.rs", status(unchanged, modified)),
            ],
        );
        let cases = [
            ("partial.rs", "reviewed\n", true),
            ("staged.rs", "reviewed\n", false),
            ("unstaged.rs", "head\n", true),
        ];
        fs.with_git_state(path!("/project/.git").as_ref(), true, |state| {
            for (name, index, _) in cases {
                let path = RepoPath::new(name).expect("repository path");
                state.head_contents.insert(path.clone(), "head\n".into());
                state.index_contents.insert(path, index.into());
            }
        })
        .expect("repository");
        let project = project::Project::test(fs, [path!("/project").as_ref()], cx).await;
        let (root, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        cx.simulate_resize(gpui::size(px(1600.), px(900.)));
        cx.run_until_parked();
        let workspace = root.read_with(cx, |root, _| root.workspace().clone());
        let repository = project.read_with(cx, |project, cx| {
            project.active_repository(cx).expect("repository")
        });
        for (name, index, has_changes) in cases {
            let path = RepoPath::new(name).expect("repository path");
            let project_path = repository.read_with(cx, |repository, cx| {
                repository
                    .repo_path_to_project_path(&path, cx)
                    .expect("file")
            });
            let source = workspace
                .update_in(cx, |workspace, window, cx| {
                    workspace.open_path(project_path, None, true, window, cx)
                })
                .await
                .expect("source file");
            let click = |cx: &mut gpui::VisualTestContext| {
                cx.run_until_parked();
                cx.refresh().expect("render quick actions");
                let bounds = cx.debug_bounds("ICON-Diff").expect("Open File Diff");
                cx.simulate_click(bounds.center(), Default::default());
                cx.run_until_parked();
                workspace.read_with(cx, |workspace, cx| {
                    let pane = workspace.active_pane().read(cx);
                    let diff = workspace.active_item_as::<SoloDiffView>(cx).expect("diff");
                    assert_eq!(
                        pane.preview_item().expect("preview").item_id(),
                        diff.entity_id()
                    );
                    assert_eq!(
                        diff.read(cx)
                            .diff_base_for_repo_path(&repository, &path, cx),
                        Some(DiffBase::Index)
                    );
                    let editor = workspace.active_item_as::<Editor>(cx).expect("diff editor");
                    let buffer = editor.read(cx).buffer().read(cx);
                    assert_eq!(buffer.snapshot(cx).has_diff_hunks(), has_changes, "{name}");
                    if has_changes {
                        let file = buffer.all_buffers_iter().next().expect("file");
                        let changes = buffer.diff_for(file.read(cx).remote_id()).expect("changes");
                        assert_eq!(
                            changes.read(cx).base_text_string(cx).as_deref(),
                            Some(index)
                        );
                    }
                    diff
                })
            };
            let first = click(cx);
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.activate_item(source.as_ref(), true, true, window, cx);
            });
            assert_eq!(click(cx), first);
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.activate_item(source.as_ref(), true, true, window, cx);
            });
            cx.run_until_parked();
            cx.dispatch_action(git::OpenFileDiff);
            cx.run_until_parked();
            workspace.read_with(cx, |workspace, cx| {
                let diff = workspace
                    .active_item_as::<SoloDiffView>(cx)
                    .expect("regular diff");
                assert_eq!(
                    diff.read(cx)
                        .diff_base_for_repo_path(&repository, &path, cx),
                    Some(DiffBase::Head)
                );
            });
        }
    }

    #[gpui::test]
    async fn test_quick_action_bar_fold_toggle(cx: &mut gpui::TestAppContext) {
        let app_state = crate::zed::tests::init_test(cx);
        let project = project::Project::test(app_state.fs.clone(), [], cx).await;
        let (root, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        cx.simulate_resize(gpui::size(px(1600.), px(900.)));
        let workspace = root.read_with(cx, |root, _| root.workspace().clone());
        let editor = workspace
            .update_in(cx, Editor::new_in_workspace)
            .await
            .expect("new editor");
        editor.update_in(cx, |editor, window, cx| {
            editor.set_text("one\n    first\ntwo\n    second\n", window, cx);
        });
        let click = |selector, cx: &mut gpui::VisualTestContext| {
            cx.run_until_parked();
            cx.refresh().expect("render quick actions");
            let bounds = cx.debug_bounds(selector).expect("toolbar button");
            cx.simulate_click(bounds.center(), Default::default());
            cx.run_until_parked();
        };
        let folds = |cx: &mut gpui::VisualTestContext| {
            editor.update(cx, |editor, cx| {
                let snapshot = editor.display_snapshot(cx);
                snapshot
                    .folds_in_range(editor::MultiBufferOffset(0)..snapshot.buffer_snapshot().len())
                    .count()
            })
        };
        click("ICON-FoldVertical", cx);
        assert_eq!(folds(cx), 2);
        click("ICON-ExpandVertical", cx);
        assert_eq!(folds(cx), 0);
        editor.update_in(cx, |editor, window, cx| {
            let range = editor::MultiBufferOffset(3)..editor::MultiBufferOffset(13);
            editor.fold_ranges(vec![range], false, window, cx);
        });
        assert_eq!(folds(cx), 1);
        click("ICON-ExpandVertical", cx);
        assert_eq!(folds(cx), 0);
        let wrap = editor.read_with(cx, |editor, cx| editor.soft_wrap_mode(cx));
        click("ICON-TextWrap", cx);
        assert_ne!(
            editor.read_with(cx, |editor, cx| editor.soft_wrap_mode(cx)),
            wrap
        );
        assert!(cx.debug_bounds("ICON-PlayOutlined").is_some());
    }
}
