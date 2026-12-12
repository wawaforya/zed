use editor::{Editor, EditorEvent, EditorSettings, SplittableEditor};
use gpui::{
    App, Context, Div, Empty, Entity, EntityId, FocusHandle, Focusable, Task, Window, actions,
    prelude::*,
};
use search::{SearchOption, SearchOptions, SearchSource};
use settings::Settings as _;
use ui::{Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::searchable::{Direction, SearchToken, SearchableItem};
use zed_actions::buffer_search;

actions!(git_graph_next, [SearchForward, SearchBackward]);

#[derive(Clone, Copy, PartialEq, Eq)]
struct SearchTarget {
    editor: EntityId,
    split: bool,
    edit_count: usize,
}

pub(crate) struct DiffSearch {
    editor: Entity<SplittableEditor>,
    query: Entity<Editor>,
    options: SearchOptions,
    target: Option<SearchTarget>,
    matches: Vec<<SplittableEditor as SearchableItem>::Match>,
    token: SearchToken,
    active: Option<usize>,
    error: Option<SharedString>,
    pending: Option<Task<()>>,
    pending_navigation: Option<Direction>,
    vim_direction: Option<Direction>,
}

impl DiffSearch {
    pub(crate) fn new(
        editor: Entity<SplittableEditor>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let query = cx.new(|cx| {
            let mut input = Editor::single_line(window, cx);
            input.set_placeholder_text("Search in file…", window, cx);
            input
        });
        cx.subscribe_in(
            &query,
            window,
            |this, _, event: &EditorEvent, window, cx| {
                if matches!(event, EditorEvent::BufferEdited) && this.target.is_some() {
                    this.refresh(window, cx);
                }
            },
        )
        .detach();
        cx.observe_in(&editor, window, |this, _, window, cx| {
            this.refresh_if_changed(window, cx);
        })
        .detach();
        // Updating highlights itself emits MatchesInvalidated. Only content and side
        // changes require a new search in this read-only editor.
        cx.subscribe_in(
            &editor,
            window,
            |this, _, event: &EditorEvent, window, cx| {
                if this.target.is_none() {
                    return;
                }
                match event {
                    EditorEvent::BufferEdited | EditorEvent::FocusedIn => {
                        this.refresh_if_changed(window, cx)
                    }
                    EditorEvent::SelectionsChanged { local: true } if !this.matches.is_empty() => {
                        if this.target == Some(this.current_target(cx)) {
                            this.update_active(false, window, cx);
                        }
                    }
                    _ => {}
                }
            },
        )
        .detach();
        Self {
            editor,
            query,
            options: SearchOptions::from_settings(&EditorSettings::get_global(cx).search),
            target: None,
            matches: Vec::new(),
            token: SearchToken::default(),
            active: None,
            error: None,
            pending: None,
            pending_navigation: None,
            vim_direction: None,
        }
    }

    fn current_target(&self, cx: &App) -> SearchTarget {
        let editor = self.editor.read(cx);
        let side = editor.focused_editor();
        SearchTarget {
            editor: side.entity_id(),
            split: editor.is_split(),
            edit_count: side.read(cx).buffer().read(cx).snapshot(cx).edit_count(),
        }
    }

    fn refresh_if_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .target
            .is_some_and(|target| target != self.current_target(cx))
        {
            self.refresh(window, cx);
        }
    }

    pub(crate) fn open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.deploy(None, true, window, cx);
    }

    fn deploy(
        &mut self,
        vim_direction: Option<Direction>,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.vim_direction = vim_direction;
        if vim_direction.is_none() && self.target.is_none() {
            let seed = self
                .editor
                .update(cx, |editor, cx| editor.query_suggestion(None, window, cx));
            if !seed.is_empty() && !seed.contains(['\r', '\n']) {
                let seed = if self.options.contains(SearchOptions::REGEX) {
                    regex::escape(&seed)
                } else {
                    seed
                };
                self.query
                    .update(cx, |query, cx| query.set_text(seed, window, cx));
            }
        }
        if focus {
            self.focus_handle(cx).focus(window, cx);
            self.query.update(cx, |query, cx| {
                query.select_all(&Default::default(), window, cx)
            });
        }
        self.refresh(window, cx);
    }

    fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.pending = None;
        self.pending_navigation = None;
        self.target = None;
        self.matches.clear();
        self.active = None;
        self.editor.update(cx, |editor, cx| {
            editor.clear_matches(window, cx);
            editor.search_bar_visibility_changed(false, window, cx);
        });
        self.editor.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.pending = None;
        self.pending_navigation = None;
        self.active = None;
        self.matches.clear();
        self.error = None;
        let target = self.current_target(cx);
        self.target = Some(target);
        self.editor.update(cx, |editor, cx| {
            editor.search_bar_visibility_changed(true, window, cx);
            editor.clear_matches(window, cx);
        });
        cx.notify();
        let text = self.query.read(cx).text(cx);
        if text.is_empty() {
            return;
        }
        let query = match self.options.build_query(
            text,
            Default::default(),
            Default::default(),
            false,
            None,
        ) {
            Ok(query) => query,
            Err(error) => {
                self.error = Some(error.to_string().into());
                return;
            }
        };
        let search = self.editor.update(cx, |editor, cx| {
            editor.find_matches_with_token(query.into(), window, cx)
        });
        self.pending = Some(cx.spawn_in(window, async move |this, cx| {
            let (matches, token) = search.await;
            this.update_in(cx, |this, window, cx| {
                if this.target != Some(target) {
                    return;
                }
                this.pending = None;
                if this.current_target(cx) != target {
                    this.refresh(window, cx);
                    return;
                }
                this.matches = matches;
                this.token = token;
                this.update_active(true, window, cx);
                if let Some(direction) = this.pending_navigation.take()
                    && (this.focus_handle(cx).is_focused(window)
                        || this.editor.focus_handle(cx).is_focused(window))
                {
                    this.navigate(direction, window, cx);
                }
                cx.notify();
            })
            .log_err();
        }));
    }

    fn active_match_selected(&self, cx: &App) -> bool {
        let Some(range) = self.active.and_then(|index| self.matches.get(index)) else {
            return false;
        };
        let editor = self.editor.read(cx).focused_editor().read(cx);
        editor.selections.newest_anchor().range() == editor.range_for_match(range)
    }

    fn update_active(&mut self, initial: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_match_selected(cx) {
            return;
        }
        let direction = self.vim_direction.unwrap_or(Direction::Next);
        let index = self.editor.update(cx, |editor, cx| {
            editor.active_match_index(direction, &self.matches, self.token, window, cx)
        });
        if let Some(index) = index
            && self.active != Some(index)
        {
            self.activate(
                index,
                initial && self.vim_direction.is_none() && self.focus_handle(cx).is_focused(window),
                window,
                cx,
            );
        }
    }

    fn activate(
        &mut self,
        index: usize,
        select: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active = Some(index);
        self.editor.update(cx, |editor, cx| {
            editor.update_matches(&self.matches, self.active, self.token, window, cx);
            if select {
                editor.activate_match(index, &self.matches, self.token, window, cx);
            }
        });
        cx.notify();
    }

    fn navigate(&mut self, direction: Direction, window: &mut Window, cx: &mut Context<Self>) {
        self.refresh_if_changed(window, cx);
        if self.vim_direction.is_some() && self.focus_handle(cx).is_focused(window) {
            self.editor.focus_handle(cx).focus(window, cx);
        }
        if self.pending.is_some() {
            self.pending_navigation = Some(direction);
            return;
        }
        let Some(index) = self.active else {
            return;
        };
        let direction = if self.vim_direction == Some(Direction::Prev) {
            direction.opposite()
        } else {
            direction
        };
        // Moving strictly past the cursor skips adjacent matches when the cursor
        // is at the end of a selection. Step by index in that case.
        let next = if self.active_match_selected(cx) {
            self.editor.update(cx, |editor, cx| {
                editor.match_index_for_direction(
                    &self.matches,
                    index,
                    direction,
                    1,
                    self.token,
                    window,
                    cx,
                )
            })
        } else {
            let side = self.editor.read(cx).focused_editor().clone();
            side.update(cx, |editor, cx| {
                editor.match_index_for_direction(
                    &self.matches,
                    index,
                    direction,
                    1,
                    self.token,
                    window,
                    cx,
                )
            })
        };
        self.activate(next, true, window, cx);
    }

    fn toggle(&mut self, option: SearchOptions, window: &mut Window, cx: &mut Context<Self>) {
        if self.target.is_some() {
            self.options.toggle(option);
            self.refresh(window, cx);
        }
    }

    #[cfg(test)]
    pub(crate) fn results(&self) -> (Option<usize>, usize, bool) {
        (self.active, self.matches.len(), self.error.is_some())
    }

    pub(crate) fn bind(panel: Div, search: &Entity<Self>, window: &Window) -> Div {
        panel
            .key_context("GitGraphNextDiff")
            .on_action(window.listener_for(
                search,
                |this, action: &buffer_search::Deploy, window, cx| {
                    if !action.replace_enabled {
                        this.deploy(None, action.focus, window, cx);
                    }
                },
            ))
            .on_action(
                window.listener_for(search, |this, _: &SearchForward, window, cx| {
                    this.deploy(Some(Direction::Next), true, window, cx)
                }),
            )
            .on_action(
                window.listener_for(search, |this, _: &SearchBackward, window, cx| {
                    this.deploy(Some(Direction::Prev), true, window, cx)
                }),
            )
            .on_action(
                window.listener_for(search, |this, _: &buffer_search::Dismiss, window, cx| {
                    this.dismiss(window, cx)
                }),
            )
            .on_action(window.listener_for(
                search,
                |this, _: &buffer_search::FocusEditor, window, cx| {
                    this.editor.focus_handle(cx).focus(window, cx)
                },
            ))
            .on_action(window.listener_for(
                search,
                |this, _: &search::SelectNextMatch, window, cx| {
                    this.navigate(Direction::Next, window, cx)
                },
            ))
            .on_action(window.listener_for(
                search,
                |this, _: &search::SelectPreviousMatch, window, cx| {
                    this.navigate(Direction::Prev, window, cx)
                },
            ))
            .on_action(window.listener_for(
                search,
                |this, _: &search::ToggleCaseSensitive, window, cx| {
                    this.toggle(SearchOptions::CASE_SENSITIVE, window, cx)
                },
            ))
            .on_action(window.listener_for(
                search,
                |this, _: &search::ToggleWholeWord, window, cx| {
                    this.toggle(SearchOptions::WHOLE_WORD, window, cx)
                },
            ))
            .on_action(
                window.listener_for(search, |this, _: &search::ToggleRegex, window, cx| {
                    this.toggle(SearchOptions::REGEX, window, cx)
                }),
            )
    }
}

impl Focusable for DiffSearch {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.query.focus_handle(cx)
    }
}

impl Render for DiffSearch {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.target.is_none() {
            return Empty.into_any_element();
        }
        let focus = self.focus_handle(cx);
        let count = self.matches.len();
        let counter = if self.pending.is_some() {
            "…".to_string()
        } else if self.error.is_some() {
            "Invalid".to_string()
        } else {
            format!("{}/{count}", self.active.map_or(0, |index| index + 1))
        };
        let failed = self.error.is_some()
            || (self.pending.is_none() && count == 0 && !self.query.read(cx).text(cx).is_empty());
        h_flex()
            .id("git-graph-diff-search")
            .debug_selector(|| "git-graph-diff-search".into())
            .key_context("GitGraphSearchBar")
            .w(px(480.))
            .flex_none()
            .mx_2()
            .gap_1()
            .child(
                h_flex()
                    .key_context("GitGraphNextDiffSearch")
                    .track_focus(&focus)
                    .h_7()
                    .flex_1()
                    .min_w_0()
                    .px_1()
                    .rounded_md()
                    .border_1()
                    .border_color(if failed {
                        cx.theme().status().error
                    } else {
                        cx.theme().colors().border_variant
                    })
                    .bg(cx.theme().colors().toolbar_background)
                    .child(div().flex_1().min_w_0().child(self.query.clone()))
                    .children(
                        [
                            SearchOption::CaseSensitive,
                            SearchOption::WholeWord,
                            SearchOption::Regex,
                        ]
                        .into_iter()
                        .map(|option| {
                            option
                                .as_button(self.options, SearchSource::Buffer, focus.clone())
                                .into_any_element()
                        }),
                    ),
            )
            .child(
                div()
                    .id("diff-search-count")
                    .when_some(self.error.clone(), |this, error| {
                        this.tooltip(move |_, cx| Tooltip::simple(error.clone(), cx))
                    })
                    .child(Label::new(counter).size(LabelSize::Small).color(if failed {
                        Color::Error
                    } else {
                        Color::Muted
                    })),
            )
            .children(
                [
                    (Direction::Prev, IconName::ChevronUp, "Previous Match"),
                    (Direction::Next, IconName::ChevronDown, "Next Match"),
                ]
                .into_iter()
                .map(|(direction, icon, label)| {
                    IconButton::new(label, icon)
                        .icon_size(IconSize::Small)
                        .disabled(count == 0)
                        .tooltip(Tooltip::text(label))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.navigate(direction, window, cx)
                        }))
                }),
            )
            .child(
                IconButton::new("close-diff-search", IconName::Close)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::text("Close Search"))
                    .on_click(cx.listener(|this, _, window, cx| this.dismiss(window, cx))),
            )
            .into_any_element()
    }
}
