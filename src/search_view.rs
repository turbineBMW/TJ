//! The search dialog (Ctrl+Shift+F by default): what was said in every thread, archived ones
//! included. Type words or a `"quoted phrase"`; Enter opens the thread at the message picked,
//! with its find bar on the match. The searching itself is `search.rs`.

use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::base::{h_flex, v_flex};
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _, WindowExt as _,
    input::{Input, InputEvent, InputState, MoveDown, MoveUp},
};
use gpui_kit::{TestSupportExt as _, prelude::FluentBuilder as _, *};

use crate::search::{Cancel, Hit, Query, Results, SharedIndex, Source};
use crate::workspace::Workspace;

const CONTEXT: &str = "ThreadSearch";
const ROW_HEIGHT: f32 = 74.;
/// The list scrolls past this; only the rows in view are built.
const MAX_LIST_HEIGHT: f32 = 520.;

gpui_kit::actions!(thread_search, [ToggleScope]);

/// Alt+P searches this project only, or every project again.
pub fn bindings() -> Vec<KeyBinding> {
    vec![KeyBinding::new("alt-p", ToggleScope, Some(CONTEXT))]
}

pub struct SearchView {
    workspace: WeakEntity<Workspace>,
    input: Entity<InputState>,
    /// What was searched for last, or is being searched for.
    query: Query,
    /// Every thread, as they were when the dialog opened.
    sources: Vec<Arc<Source>>,
    /// Only search the project on show.
    here: bool,
    results: Rc<Results>,
    /// The row picked.
    selected: usize,
    scroll: UniformListScrollHandle,
    /// The search under way; replacing it cancels it. `results` are an older query's until then.
    running: Option<(Task<()>, Cancel)>,
    /// Enter was pressed before the results were in: open the first one when they are.
    open_first: bool,
    _typed: Subscription,
}

impl SearchView {
    pub fn new(
        workspace: WeakEntity<Workspace>,
        sources: Vec<Arc<Source>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Search messages, or a \"quoted phrase\""));
        let typed = cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| match event {
            // Also sent for Enter, which changes nothing.
            InputEvent::Change if this.query != Query::parse(&this.input.read(cx).value()) => this.search(window, cx),
            InputEvent::PressEnter { .. } => this.open_selected(window, cx),
            _ => {}
        });
        let mut this = Self {
            workspace,
            input,
            query: Query::default(),
            sources,
            here: false,
            results: Default::default(),
            selected: 0,
            scroll: UniformListScrollHandle::new(),
            running: None,
            open_first: false,
            _typed: typed,
        };
        // Reads the transcripts while the query is being typed.
        this.search(window, cx);
        this
    }

    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |i, cx| i.focus(window, cx));
    }

    fn search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.query = Query::parse(&self.input.read(cx).value());
        let query = self.query.clone();
        let sources: Vec<_> = self.sources.iter().filter(|s| s.here || !self.here).cloned().collect();
        let index = cx.default_global::<SharedIndex>().0.clone();
        let cancel = Cancel::default();
        let cancelled = cancel.flag();
        let task = cx.spawn_in(window, async move |this, cx| {
            let search = cx.background_executor().spawn(async move { index.search(&query, &sources, &cancelled) });
            // None: another search has replaced this one.
            let Some(results) = search.await else { return };
            this.update_in(cx, |this, window, cx| {
                this.running = None;
                this.results = Rc::new(results);
                this.selected = 0;
                this.scroll.scroll_to_item(0, ScrollStrategy::Top);
                if std::mem::take(&mut this.open_first) {
                    this.open_selected(window, cx);
                }
                cx.notify();
            })
            .ok();
        });
        self.open_first = false;
        self.running = Some((task, cancel));
        cx.notify();
    }

    fn move_selection(&mut self, step: isize, cx: &mut Context<Self>) {
        let count = self.results.hits.len();
        if count == 0 {
            return;
        }
        self.selected = (self.selected as isize + step).rem_euclid(count as isize) as usize;
        self.scroll.scroll_to_item(self.selected, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn toggle_scope(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.here = !self.here;
        self.search(window, cx);
    }

    fn open_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some() {
            self.open_first = true;
        } else if let Some(hit) = self.results.hits.get(self.selected).cloned() {
            self.open(&hit, window, cx);
        }
    }

    /// Close the dialog and show the message in its thread.
    fn open(&mut self, hit: &Hit, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.input.read(cx).value();
        let (workspace, thread, message) = (self.workspace.clone(), hit.source.thread.clone(), hit.message);
        window.close_dialog(cx);
        let _ = workspace.update(cx, |w, cx| w.open_found(&thread, &text, message, window, cx));
    }

    fn render_hit(&self, ix: usize, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let hit = &self.results.hits[ix];
        let theme = cx.theme();
        let (fg, muted) = (theme.foreground, theme.foreground.opacity(0.6));
        let (hover, picked) = (theme.accent.opacity(0.5), theme.accent);
        let mark = HighlightStyle {
            background_color: Some(crate::thread::find::mark_colors(cx).0),
            font_weight: Some(FontWeight::SEMIBOLD),
            ..Default::default()
        };
        let small = |text: String| div().flex_none().text_xs().text_color(muted).child(text);
        let source = &hit.source;
        v_flex()
            .id(("search-hit", ix))
            .test_support()
            .w_full()
            .h(px(ROW_HEIGHT))
            .px_2()
            .py_1()
            .gap_0p5()
            .rounded_md()
            .cursor_pointer()
            .overflow_hidden()
            .when(ix == self.selected, |el| el.bg(picked))
            .hover(|el| el.bg(hover))
            .on_click(cx.listener(move |this, _, window, cx| {
                if let Some(hit) = this.results.hits.get(ix).cloned() {
                    this.open(&hit, window, cx);
                }
            }))
            .child(
                h_flex()
                    .gap_2()
                    .child(small(source.project.clone()).max_w(px(180.)).truncate())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(fg)
                            .child(source.title.clone()),
                    )
                    .when(hit.more > 0, |el| el.child(small(format!("+{} more in this thread", hit.more))))
                    .when(source.archived, |el| el.child(small("Archived".into())))
                    .child(small(crate::notes_view::ago(source.updated_at))),
            )
            .child(
                h_flex()
                    .items_start()
                    .gap_2()
                    .child(small(if hit.you { "You" } else { "Agent" }.into()).w(px(36.)).pt(px(2.)))
                    .child(
                        div().flex_1().min_w_0().text_sm().line_clamp(2).text_color(fg.opacity(0.85)).child(
                            StyledText::new(hit.snippet.clone())
                                .with_highlights(hit.marks.iter().map(|range| (range.clone(), mark))),
                        ),
                    ),
            )
    }
}

impl Render for SearchView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().foreground.opacity(0.6);
        let results = self.results.clone();
        let scope = if self.here { "this project" } else { "all projects" };
        let plural = |n: usize, what: &str| format!("{n} {what}{}", if n == 1 { "" } else { "s" });
        let status = if self.query.is_empty() {
            format!("Finds messages holding every word, in {scope}")
        } else if results.hits.is_empty() {
            if self.running.is_some() { "Searching…".into() } else { format!("No messages match in {scope}") }
        } else {
            let (messages, threads) = (plural(results.messages, "message"), plural(results.threads, "thread"));
            format!("{messages} in {threads}, in {scope}")
        };
        let height = (results.hits.len() as f32 * ROW_HEIGHT).min(MAX_LIST_HEIGHT);
        let list = uniform_list(
            "search-list",
            results.hits.len(),
            cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                range.map(|ix| this.render_hit(ix, cx)).collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.scroll)
        .w_full()
        .h(px(height));

        v_flex()
            .key_context(CONTEXT)
            .gap_3()
            // The query keeps the keyboard; Up and Down move through the list instead of its text.
            .capture_action(cx.listener(|this, _: &MoveUp, _, cx| {
                this.move_selection(-1, cx);
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|this, _: &MoveDown, _, cx| {
                this.move_selection(1, cx);
                cx.stop_propagation();
            }))
            .on_action(cx.listener(|this, _: &ToggleScope, window, cx| this.toggle_scope(window, cx)))
            .child(Input::new(&self.input).cleanable(true).prefix(Icon::new(IconName::Search).xsmall()))
            .when(!results.hits.is_empty(), |el| el.child(list))
            .child(div().id("search-status").test_support().text_xs().text_color(muted).child(status))
            .child(
                h_flex().gap_1().text_xs().text_color(muted).child("↑↓ move · Enter opens · Esc closes ·").child(
                    div()
                        .id("search-scope")
                        .test_support()
                        .cursor_pointer()
                        .hover(|el| el.underline())
                        .on_click(cx.listener(|this, _, window, cx| this.toggle_scope(window, cx)))
                        .child(if self.here {
                            "Alt+P searches all projects"
                        } else {
                            "Alt+P searches this project only"
                        }),
                ),
            )
    }
}
