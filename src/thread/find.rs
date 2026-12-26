//! Find in this thread (F3 by default): a bar over the conversation that marks every match and
//! steps through them. A result of the search dialog opens its thread with this bar too, on the
//! match picked there.
//!
//! What's searched is the text as it's drawn, so a phrase is found across bold words and the
//! marks sit exactly on it. Matching runs in the background, and again when that text changes.

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::base::{RangeHighlight, RenderedText};
use gpui_kit::component::Icon;
use gpui_kit::component::input::{Escape, MoveDown, MoveUp};

use super::*;
use crate::search::{Cancel, Folded, Query, merge};

/// How long text that changes by itself (a reply streaming in) settles before it's searched again.
const SETTLE: Duration = Duration::from_millis(100);

/// Where to go once the matches are known.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Go {
    /// The first match from the top of the view on: the query changed.
    Nearest,
    /// The match in this row, as soon as its text is ready: a search result was opened.
    Row(usize),
}

pub(super) struct Find {
    input: Entity<InputState>,
    query: Query,
    /// The rows searched last, with the views and text they hold.
    rows: Vec<Shown>,
    /// How many rows the thread had then.
    row_count: usize,
    /// By row: the places to mark.
    marks: BTreeMap<usize, Vec<Place>>,
    stops: Vec<Stop>,
    current: Option<usize>,
    go: Option<Go>,
    running: Option<(Task<()>, Cancel)>,
    /// The text changed while a search was running.
    again: bool,
    /// Tells when a row's text changes, by its view.
    watched: HashMap<EntityId, Subscription>,
    _typed: Subscription,
}

/// A place in one of a row's parts.
#[derive(Clone, Debug, PartialEq, PartialOrd)]
struct Place {
    part: usize,
    start: usize,
    end: usize,
}

/// Where Next and Previous go: each match of a word or phrase, or each message holding several.
#[derive(Clone, Debug, PartialEq, PartialOrd)]
struct Stop {
    row: usize,
    place: Place,
}

struct Shown {
    row: usize,
    parts: Vec<Part>,
}

/// A piece of a row's text.
#[derive(Clone)]
enum Part {
    View(Entity<TextViewState>, RenderedText),
    Plain(SharedString),
}

/// [`Part`] without its view, for the background.
enum PartText {
    Rendered(RenderedText),
    Plain(SharedString),
}

/// A row, and the text of its parts.
type RowText = (usize, Vec<PartText>);

/// A row's matches: the places to mark, and the stops in it.
type RowMatches = (usize, Vec<Place>, Vec<Place>);

/// Search each row's text; `None` when cancelled.
fn match_rows(query: &Query, rows: Vec<RowText>, cancelled: &AtomicBool) -> Option<Vec<RowMatches>> {
    let mut found = Vec::new();
    for (row, parts) in rows {
        if cancelled.load(Ordering::Relaxed) {
            return None;
        }
        let mut text = String::new();
        let mut spans = Vec::new();
        for part in &parts {
            let part = match part {
                PartText::Rendered(text) => text.as_str(),
                PartText::Plain(text) => text,
            };
            spans.push(text.len()..text.len() + part.len());
            text.push_str(part);
            text.push('\n');
        }
        // A match over the end of one part is a place in each.
        let places = |range: Range<usize>| {
            spans.iter().enumerate().filter_map(move |(part, span)| {
                let (start, end) = (range.start.max(span.start), range.end.min(span.end));
                (start < end).then(|| Place { part, start: start - span.start, end: end - span.start })
            })
        };
        let Some(matched) = query.find(&Folded::new(&text)) else { continue };
        let stops: Vec<Place> = if query.is_single() {
            matched.ranges.iter().filter_map(|range| places(range.clone()).next()).collect()
        } else {
            places(matched.best).next().into_iter().collect()
        };
        found.push((row, merge(matched.ranges).into_iter().flat_map(places).collect(), stops));
    }
    Some(found)
}

impl ThreadView {
    /// The rows holding what `search::Extractor` collects, in the same order.
    fn searchable_rows(&self) -> impl Iterator<Item = usize> + '_ {
        let searchable = |row: &Row| match row {
            Row::User(..) | Row::Assistant(_) => true,
            Row::Approval(row) => matches!(row.kind, ApprovalKind::Question(_) | ApprovalKind::Plan(_)),
            _ => false,
        };
        self.rows.iter().enumerate().filter(move |(_, row)| searchable(row)).map(|(ix, _)| ix)
    }

    fn row_parts(&self, ix: usize, cx: &App) -> Vec<Part> {
        let view = |view: &Entity<TextViewState>| Part::View(view.clone(), view.read(cx).rendered_text());
        match &self.rows[ix] {
            Row::User(body, ..) => vec![view(body)],
            Row::Assistant(row) => {
                let card = row.summary.iter().flat_map(|(_, card)| card.views());
                std::iter::once(&row.body).chain(card).map(view).collect()
            }
            Row::Approval(ApprovalRow { kind: ApprovalKind::Plan(plan), .. }) => vec![view(plan)],
            // In the order `render_row` marks them: each header and question, then the answer.
            Row::Approval(ApprovalRow { kind: ApprovalKind::Question(card), outcome, .. }) => card
                .questions
                .iter()
                .flat_map(|q| [&q.header, &q.question])
                .chain(outcome)
                .map(|text| Part::Plain(text.clone().into()))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Open the find bar, or go to the next match when it's open.
    pub(super) fn find_next(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.find.is_some() {
            self.step_find(1, cx);
        }
        self.open_find(window, cx);
    }

    pub(super) fn find_previous(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.find.is_some() {
            self.step_find(-1, cx);
        }
        self.open_find(window, cx);
    }

    /// Show the find bar and put the caret in it.
    fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let find = self.find.get_or_insert_with(|| {
            let hint = match crate::keybindings::label("search_threads", cx) {
                Some(key) => format!("Find in this thread ({key} searches every thread)"),
                None => "Find in this thread".into(),
            };
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(hint));
            let typed = cx.subscribe_in(&input, window, |this, input, event: &InputEvent, _, cx| match event {
                InputEvent::Change => {
                    // Also sent for Enter, which changes nothing.
                    let query = Query::parse(&input.read(cx).value());
                    if this.find.as_ref().is_some_and(|f| f.query != query) {
                        this.look_for(query, Go::Nearest, cx);
                    }
                }
                InputEvent::PressEnter { shift, .. } => this.step_find(if *shift { -1 } else { 1 }, cx),
                _ => {}
            });
            Find {
                input,
                query: Query::default(),
                rows: Vec::new(),
                row_count: 0,
                marks: BTreeMap::new(),
                stops: Vec::new(),
                current: None,
                go: None,
                running: None,
                again: false,
                watched: HashMap::new(),
                _typed: typed,
            }
        });
        find.input.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// Show a search result: the thread's `message`th searchable message (from 0), with the
    /// search's words marked and the find bar ready to go on from there.
    pub(crate) fn show_found(&mut self, text: &str, message: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.open_find(window, cx);
        if let Some(find) = &self.find {
            find.input.update(cx, |input, cx| input.set_value(text.to_string(), window, cx));
        }
        let Some(row) = self.searchable_rows().nth(message) else { return };
        // A long reply is still being laid out; its row can be shown already.
        self.message_pin = None;
        self.scroller.update(cx, |s, cx| s.scroll_to_item(row, cx));
        self.look_for(Query::parse(text), Go::Row(row), cx);
    }

    pub(super) fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(find) = self.find.take() else { return };
        for part in find.rows.iter().filter(|r| find.marks.contains_key(&r.row)).flat_map(|r| &r.parts) {
            if let Part::View(view, _) = part {
                view.update(cx, |v, cx| v.clear_range_highlights(cx));
            }
        }
        let prompt = self.prompt_focus(cx);
        window.focus(&prompt, cx);
        cx.notify();
    }

    fn look_for(&mut self, query: Query, go: Go, cx: &mut Context<Self>) {
        let Some(find) = &mut self.find else { return };
        find.query = query;
        find.go = Some(go);
        self.search_rows(Duration::ZERO, cx);
    }

    /// The thread is drawn: search again if it has new rows.
    pub(super) fn refresh_find(&mut self, cx: &mut Context<Self>) {
        if self.find.as_ref().is_some_and(|f| f.row_count != self.rows.len()) {
            self.find_text_changed(cx);
        }
    }

    fn find_text_changed(&mut self, cx: &mut Context<Self>) {
        let Some(find) = &mut self.find else { return };
        // A search under way finishes first: replacing it for every piece of a streaming reply
        // would keep any from finishing.
        if find.running.is_some() {
            find.again = true;
        } else {
            self.search_rows(SETTLE, cx);
        }
    }

    /// Search the thread after `delay`, in place of any search under way.
    fn search_rows(&mut self, delay: Duration, cx: &mut Context<Self>) {
        let Some(find) = &mut self.find else { return };
        let cancel = Cancel::default();
        let cancelled = cancel.flag();
        find.again = false;
        let task = cx.spawn(async move |this, cx| {
            if !delay.is_zero() {
                cx.background_executor().timer(delay).await;
            }
            let Ok(Some((query, rows))) = this.update(cx, |t, cx| t.rows_to_search(cx)) else { return };
            let found = cx.background_executor().spawn(async move { match_rows(&query, rows, &cancelled) }).await;
            if let Some(found) = found {
                this.update(cx, |t, cx| t.show_matches(found, cx)).ok();
            }
        });
        find.running = Some((task, cancel));
    }

    /// Take down the rows' text as it is now, and watch it for changes.
    fn rows_to_search(&mut self, cx: &mut Context<Self>) -> Option<(Query, Vec<RowText>)> {
        self.find.as_ref()?;
        let rows: Vec<Shown> =
            self.searchable_rows().map(|row| Shown { row, parts: self.row_parts(row, cx) }).collect();
        let find = self.find.as_mut()?;
        find.again = false;
        find.row_count = self.rows.len();
        for part in rows.iter().flat_map(|r| &r.parts) {
            if let Part::View(view, _) = part {
                find.watched.entry(view.entity_id()).or_insert_with(|| {
                    let mut seen = view.read(cx).rendered_text();
                    cx.observe(view, move |this, view, cx| {
                        // Marking a view notifies it too; only new text needs another search.
                        let text = view.read(cx).rendered_text();
                        if text != seen {
                            seen = text;
                            this.find_text_changed(cx);
                        }
                    })
                });
            }
        }
        let texts = rows
            .iter()
            .map(|r| {
                let text = |part: &Part| match part {
                    Part::View(_, text) => PartText::Rendered(text.clone()),
                    Part::Plain(text) => PartText::Plain(text.clone()),
                };
                (r.row, r.parts.iter().map(text).collect())
            })
            .collect();
        find.rows = rows;
        Some((find.query.clone(), texts))
    }

    fn show_matches(&mut self, found: Vec<RowMatches>, cx: &mut Context<Self>) {
        let top = self.scroller.read(cx).logical_scroll_top().item_ix;
        let Some(find) = &mut self.find else { return };
        find.running = None;
        let before = find.current.and_then(|ix| find.stops.get(ix)).cloned();
        let was_marked = std::mem::take(&mut find.marks);
        find.stops.clear();
        for (row, marks, stops) in found {
            find.marks.insert(row, marks);
            find.stops.extend(stops.into_iter().map(|place| Stop { row, place }));
        }
        let from = |row: usize| find.stops.iter().position(|s| s.row >= row);
        let last = find.stops.len().checked_sub(1);
        let goes = match find.go {
            Some(Go::Nearest) => {
                find.go = None;
                find.current = from(top).or(last);
                find.current
            }
            Some(Go::Row(row)) => {
                find.current = find.stops.iter().position(|s| s.row == row);
                if find.current.is_some() {
                    find.go = None;
                }
                find.current
            }
            // The text moved on by itself: stay on the same match, without scrolling.
            None => {
                find.current = before.and_then(|b| find.stops.iter().position(|s| *s >= b)).or(last);
                None
            }
        };
        let rows: HashSet<usize> = was_marked.into_keys().chain(find.marks.keys().copied()).collect();
        let again = find.again;
        self.paint_marks(&rows, cx);
        if let Some(stop) = goes {
            self.reveal_stop(stop, cx);
        }
        if again {
            self.search_rows(SETTLE, cx);
        }
        cx.notify();
    }

    /// Go to the next (1) or previous (-1) match, wrapping round.
    fn step_find(&mut self, by: isize, cx: &mut Context<Self>) {
        let Some(find) = &mut self.find else { return };
        // The matches of a query just changed are on their way, and the nearest will be shown.
        if find.stops.is_empty() || find.go == Some(Go::Nearest) {
            return;
        }
        find.go = None;
        let count = find.stops.len() as isize;
        let old = find.current;
        let new = match old {
            Some(ix) => (ix as isize + by).rem_euclid(count) as usize,
            None if by > 0 => 0,
            None => count as usize - 1,
        };
        find.current = Some(new);
        let rows = old.into_iter().chain([new]).map(|ix| find.stops[ix].row).collect();
        self.paint_marks(&rows, cx);
        self.reveal_stop(new, cx);
        cx.notify();
    }

    fn reveal_stop(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(find) = &self.find else { return };
        let Some(Stop { row, place }) = find.stops.get(ix).cloned() else { return };
        let part = find.rows.iter().find(|r| r.row == row).and_then(|r| r.parts.get(place.part)).cloned();
        self.message_pin = None;
        // The row first, so it's laid out; then the line of the match, when the row is taller
        // than the view.
        self.scroller.update(cx, |s, cx| s.scroll_to_item(row, cx));
        if let Some(Part::View(view, _)) = part {
            // Text that changed since is searched again, so a refused range is no loss.
            view.update(cx, |v, cx| v.reveal_range(place.start..place.end, cx)).ok();
        }
    }

    /// Mark the matches in `rows`, and clear the ones that have none now.
    fn paint_marks(&self, rows: &HashSet<usize>, cx: &mut Context<Self>) {
        let Some(find) = &self.find else { return };
        let (mark, current_mark) = mark_colors(cx);
        let current = find.current.and_then(|ix| find.stops.get(ix));
        for shown in find.rows.iter().filter(|r| rows.contains(&r.row)) {
            for (ix, part) in shown.parts.iter().enumerate() {
                let Part::View(view, searched) = part else { continue };
                let marks = find.marks.get(&shown.row).into_iter().flatten().filter(|p| p.part == ix);
                let current = current.filter(|s| s.row == shown.row && s.place.part == ix).map(|s| &s.place);
                let marks: Vec<RangeHighlight> = marks
                    .map(|p| (p, mark))
                    .chain(current.map(|p| (p, current_mark)))
                    .map(|(p, color)| RangeHighlight::new(p.start..p.end, color))
                    .collect();
                view.update(cx, |v, cx| {
                    // Text that changed since it was searched is about to be searched again.
                    if marks.is_empty() {
                        v.clear_range_highlights(cx);
                    } else if v.rendered_text() == *searched {
                        v.set_range_highlights(marks, cx).ok();
                    }
                });
            }
        }
    }

    /// Text that isn't in a text view (a question card's), with its matches marked.
    pub(super) fn marked(&self, row: usize, part: usize, text: &str, cx: &App) -> StyledText {
        let (mark, current_mark) = mark_colors(cx);
        let mut styles = Vec::new();
        if let Some(find) = &self.find {
            let current = find.current.and_then(|ix| find.stops.get(ix)).filter(|s| s.row == row).map(|s| &s.place);
            for place in find.marks.get(&row).into_iter().flatten().filter(|p| p.part == part) {
                if text.get(place.start..place.end).is_some() {
                    let is_current =
                        current.is_some_and(|c| c.part == part && c.start < place.end && place.start < c.end);
                    let color = if is_current { current_mark } else { mark };
                    let style = HighlightStyle { background_color: Some(color), ..Default::default() };
                    styles.push((place.start..place.end, style));
                }
            }
        }
        StyledText::new(text.to_string()).with_highlights(styles)
    }

    /// The text of the match the find bar is on.
    #[cfg(test)]
    pub(crate) fn found_text(&self) -> Option<String> {
        let find = self.find.as_ref()?;
        let Stop { row, place } = find.stops.get(find.current?)?;
        let part = find.rows.iter().find(|r| r.row == *row)?.parts.get(place.part)?;
        let text = match part {
            Part::View(_, text) => text.as_str(),
            Part::Plain(text) => text,
        };
        Some(text[place.start..place.end].to_string())
    }

    pub(super) fn render_find(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let find = self.find.as_ref()?;
        let theme = cx.theme();
        let (border, muted) = (theme.border, theme.foreground.opacity(0.6));
        let what = if find.query.is_single() { "" } else { " messages" };
        let count = match (find.current, find.stops.len()) {
            _ if find.query.is_empty() => String::new(),
            (_, 0) if find.running.is_some() => "Searching…".into(),
            (_, 0) => "No matches".into(),
            (Some(ix), n) => format!("{} of {n}{what}", ix + 1),
            (None, n) => format!("{n}{what}"),
        };
        let nothing = find.stops.is_empty();
        let button =
            |id: &'static str, icon: IconName, tip: String| Button::new(id).ghost().xsmall().icon(icon).tooltip(tip);
        let bar = h_flex()
            .debug_selector(|| "find-bar".into())
            .w_full()
            .max_w(px(MAX_CONVERSATION_WIDTH))
            .gap_2()
            .px_3()
            .child(Icon::new(IconName::Search).xsmall().text_color(muted))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(Input::new(&find.input).xsmall().appearance(false))
                    .child(crate::caret::overlay(&find.input)),
            )
            .child(div().id("find-count").test_support().flex_none().text_xs().text_color(muted).child(count))
            .child(
                button("find-previous", IconName::ChevronUp, "Previous match (Shift+Enter)".into())
                    .disabled(nothing)
                    .on_click(cx.listener(|this, _, _, cx| this.step_find(-1, cx))),
            )
            .child(
                button("find-next", IconName::ChevronDown, "Next match (Enter)".into())
                    .disabled(nothing)
                    .on_click(cx.listener(|this, _, _, cx| this.step_find(1, cx))),
            )
            .child(div().flex_none().text_xs().text_color(muted).child("↑↓ or Enter step · Esc closes"))
            .child(
                button("find-close", IconName::Close, "Close (Esc)".into())
                    .on_click(cx.listener(|this, _, window, cx| this.close_find(window, cx))),
            );
        Some(
            h_flex()
                .flex_none()
                .w_full()
                .justify_center()
                .py_1()
                .border_b_1()
                .border_color(border)
                .capture_action(cx.listener(|this, _: &Escape, window, cx| {
                    this.close_find(window, cx);
                    cx.stop_propagation();
                }))
                // While a permission waits, Escape is bound to cancelling the turn instead.
                .on_action(cx.listener(|this, _: &CancelPermission, window, cx| this.close_find(window, cx)))
                .capture_action(cx.listener(|this, _: &MoveUp, _, cx| {
                    this.step_find(-1, cx);
                    cx.stop_propagation();
                }))
                .capture_action(cx.listener(|this, _: &MoveDown, _, cx| {
                    this.step_find(1, cx);
                    cx.stop_propagation();
                }))
                .child(bar)
                .into_any_element(),
        )
    }
}

/// The colours behind a match, and behind the one Next and Previous are on.
pub(crate) fn mark_colors(cx: &App) -> (Hsla, Hsla) {
    let color = cx.theme().warning;
    (color.opacity(0.3), color.opacity(0.75))
}

#[cfg(test)]
mod tests {
    // Named imports: `super::*` would bring in gpui's `test` attribute in place of the standard one.
    use super::{Row, SETTLE, ThreadSetup, ThreadView};
    use crate::agent::{AgentEvent, Decision, ScriptedAgent, ScriptedCall};
    use crate::search::tests::{prompt, reply, request, tool, write};
    use crate::store::Record;
    use crate::thread::{ApprovalKind, ApprovalRow, Backend, Status};
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        AppContext as _, Entity, Focusable as _, TestAppContext, VisualTestContext, WindowBounds, WindowOptions,
        bounds, point, px, size,
    };
    use serde_json::json;

    /// A thread replaying `records`, in a window too short for a long one.
    fn open(records: &[Record], cx: &mut TestAppContext) -> (Entity<ThreadView>, VisualTestContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::keymap::init(cx);
        });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("thread.jsonl");
        write(&path, records);
        let (window, thread) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds(point(px(0.), px(0.)), size(px(900.), px(600.))))),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| {
                    let setup = ThreadSetup { transcript: Some(path), ..Default::default() };
                    let mut thread = ThreadView::open(setup, Backend::Scripted(Vec::new()), window, cx);
                    thread.attach_scripted(ScriptedAgent::start(Vec::new()).0);
                    thread
                })
            })
            .expect("open test window")
        });
        let mut cx = VisualTestContext::from_window(window, cx);
        cx.update(|window, cx| {
            window.render_frame(cx);
            let focus = thread.read(cx).prompt_focus(cx);
            window.focus(&focus, cx);
        });
        settle(&mut cx);
        (thread, cx)
    }

    /// Let searches, parsing and scrolling finish.
    fn settle(cx: &mut VisualTestContext) {
        for _ in 0..4 {
            cx.background_executor.advance_clock(SETTLE);
            cx.run_until_parked();
            cx.update(|window, cx| window.render_frame(cx));
        }
    }

    /// The match the bar is on: its row, its text, and "2 of 5".
    fn at(thread: &Entity<ThreadView>, cx: &mut VisualTestContext) -> Option<(usize, String, String)> {
        thread.read_with(cx, |t, _| {
            let find = t.find.as_ref()?;
            let ix = find.current?;
            Some((find.stops[ix].row, t.found_text()?, format!("{} of {}", ix + 1, find.stops.len())))
        })
    }

    fn found(row: usize, text: &str, count: &str) -> Option<(usize, String, String)> {
        Some((row, text.into(), count.into()))
    }

    fn turn_over() -> Record {
        let event = AgentEvent::TurnFinished {
            cost_usd: None,
            process_total_usd: None,
            duration_ms: None,
            is_error: false,
            error: None,
        };
        Record::Event { event }
    }

    #[gpui_kit::test]
    fn f3_finds_and_steps_through_the_matches_and_escape_closes(cx: &mut TestAppContext) {
        let mut records = vec![prompt("Tell me about Alpha")];
        records
            .extend(reply(&["An **al", "pha** and\na second ALPHA.\n\n---\n\n## 80/20\n\n✅ Result: alpha it is\n"]));
        records.extend(tool("t", "Bash", "alpha in tool output"));
        let (thread, mut cx) = open(&records, cx);
        let cx = &mut cx;
        cx.simulate_keystrokes("f3");
        cx.simulate_input("alpha");
        settle(cx);
        assert_eq!(at(&thread, cx), found(0, "Alpha", "1 of 4"));
        cx.simulate_keystrokes("enter");
        assert_eq!(at(&thread, cx), found(1, "alpha", "2 of 4"));
        cx.simulate_keystrokes("f3");
        assert_eq!(at(&thread, cx), found(1, "ALPHA", "3 of 4"));
        cx.simulate_keystrokes("down");
        assert_eq!(at(&thread, cx), found(1, "alpha", "4 of 4"), "in the 80/20 card");
        cx.simulate_keystrokes("enter");
        assert_eq!(at(&thread, cx), found(0, "Alpha", "1 of 4"), "and round to the first");
        cx.simulate_keystrokes("shift-enter");
        assert_eq!(at(&thread, cx), found(1, "alpha", "4 of 4"));
        cx.simulate_keystrokes("shift-f3 up");
        assert_eq!(at(&thread, cx), found(1, "alpha", "2 of 4"));
        cx.simulate_keystrokes("tab");
        cx.simulate_input("zz");
        settle(cx);
        assert_eq!(at(&thread, cx), None, "Tab left the caret in the bar, and nothing matches now");
        cx.simulate_keystrokes("enter");

        cx.simulate_keystrokes("escape");
        assert!(thread.read_with(cx, |t, _| t.find.is_none()));
        assert!(cx.update(|window, cx| thread.read(cx).prompt_focus(cx).is_focused(window)), "back to the prompt");
    }

    #[gpui_kit::test]
    fn several_words_step_message_by_message(cx: &mut TestAppContext) {
        let mut records = vec![prompt("summary, then a cache")];
        records.extend(reply(&["Only a summary here."]));
        records.push(prompt("A cache. The cache of a summary"));
        let (thread, mut cx) = open(&records, cx);
        let cx = &mut cx;
        cx.simulate_keystrokes("f3");
        cx.simulate_input("summary cache");
        settle(cx);
        assert_eq!(at(&thread, cx), found(0, "summary, then a cache", "1 of 2"));
        cx.simulate_keystrokes("enter");
        assert_eq!(at(&thread, cx), found(2, "cache of a summary", "2 of 2"));
    }

    #[gpui_kit::test]
    fn a_result_opens_on_its_row_however_long_the_thread(cx: &mut TestAppContext) {
        let mut records = Vec::new();
        for n in 0..40 {
            records.push(prompt(&format!("Question {n}")));
            records.extend(tool(&format!("t{n}"), "Read", "needle in a tool"));
            // Long enough to be parsed in the background, with the match near its end.
            let filler = format!("Paragraph of answer {n}.\n\n").repeat(400);
            records.extend(reply(&[&filler, "Here is the nee", "dle.\n"]));
            records.push(turn_over());
        }
        let (thread, mut cx) = open(&records, cx);
        let cx = &mut cx;
        // The 20th reply: a prompt and a reply for each turn, and the tool cards don't count.
        thread.update_in(cx, |t, window, cx| t.show_found("needle", 39, window, cx));
        settle(cx);
        let row = thread.read_with(cx, |t, _| t.searchable_rows().nth(39).unwrap());
        assert_eq!(at(&thread, cx), found(row, "needle", "20 of 40"));
        let (top, focused) = cx.update(|window, cx| {
            let t = thread.read(cx);
            let focused = t.find.as_ref().unwrap().input.read(cx).focus_handle(cx).is_focused(window);
            (t.scroller.read(cx).logical_scroll_top(), focused)
        });
        assert_eq!(top.item_ix, row, "scrolled to the reply");
        assert!(top.offset_in_item > px(5000.), "and on to the match at its end: {top:?}");
        assert!(focused, "Enter goes on to the next match");
        cx.simulate_keystrokes("enter");
        settle(cx);
        assert_eq!(at(&thread, cx).unwrap().2, "21 of 40");
    }

    #[gpui_kit::test]
    fn new_text_is_searched_without_moving_off_the_match(cx: &mut TestAppContext) {
        let (thread, mut cx) = open(&[prompt("alpha one"), prompt("alpha two")], cx);
        let cx = &mut cx;
        cx.simulate_keystrokes("f3");
        cx.simulate_input("alpha");
        settle(cx);
        cx.simulate_keystrokes("enter");
        let was = at(&thread, cx).unwrap();
        thread.update(cx, |t, cx| {
            t.handle(AgentEvent::TextStarted, cx);
            t.handle(AgentEvent::TextDelta("More al".into()), cx);
        });
        settle(cx);
        assert_eq!(at(&thread, cx).unwrap().2, "2 of 2");
        thread.update(cx, |t, cx| t.handle(AgentEvent::TextDelta("pha text".into()), cx));
        settle(cx);
        assert_eq!(at(&thread, cx), found(was.0, "alpha", "2 of 3"));
    }

    #[gpui_kit::test]
    fn a_changed_query_drops_the_matches_of_the_one_before(cx: &mut TestAppContext) {
        let (thread, mut cx) = open(&[prompt("alpha"), prompt("beta")], cx);
        let cx = &mut cx;
        cx.simulate_keystrokes("f3");
        thread.update(cx, |t, cx| {
            t.look_for(super::Query::parse("alpha"), super::Go::Nearest, cx);
            // Pressing Enter before the matches are in goes nowhere.
            t.step_find(1, cx);
            t.look_for(super::Query::parse("beta"), super::Go::Nearest, cx);
        });
        settle(cx);
        assert_eq!(at(&thread, cx), found(1, "beta", "1 of 1"));
    }

    #[gpui_kit::test]
    fn escape_in_the_bar_leaves_a_waiting_permission_alone(cx: &mut TestAppContext) {
        let (thread, mut cx) = open(&[prompt("alpha")], cx);
        let cx = &mut cx;
        thread.update(cx, |t, cx| {
            let Record::Event { event } = request("p", "Bash", json!({"command": "ls"})) else { unreachable!() };
            t.handle(event, cx);
        });
        settle(cx);
        cx.simulate_keystrokes("f3");
        settle(cx);
        cx.simulate_keystrokes("escape");
        assert!(thread.read_with(cx, |t, _| t.find.is_none()));
        assert_eq!(thread.read_with(cx, |t, _| t.status), Status::AwaitingApproval);
        let answered = thread.read_with(cx, |t, _| {
            let calls = t.scripted_log.as_ref().unwrap().lock().unwrap();
            calls.iter().any(|c| matches!(c, ScriptedCall::Respond { decision: Decision::Cancel, .. }))
        });
        assert!(!answered, "the turn goes on");
    }

    /// What each searchable row says, for comparing with what the index extracted.
    fn row_texts(t: &ThreadView, cx: &gpui_kit::App) -> Vec<(bool, String)> {
        t.searchable_rows()
            .map(|ix| {
                let parts = t.row_parts(ix, cx);
                let text: Vec<String> = parts
                    .iter()
                    .map(|p| match p {
                        super::Part::View(_, text) => text.as_str().to_string(),
                        super::Part::Plain(text) => text.to_string(),
                    })
                    .collect();
                (matches!(t.rows[ix], Row::User(..)), text.join("\n"))
            })
            .collect()
    }

    #[gpui_kit::test]
    fn the_index_counts_messages_as_the_thread_does(cx: &mut TestAppContext) {
        let event = |event| Record::Event { event };
        let question = json!({"questions": [{"header": "H", "question": "Which one?", "options": [{"label": "A"}]}]});
        let mut records = vec![prompt("one")];
        records.extend(reply(&["two"]));
        // An overview update doesn't end a reply; any other tool does.
        records.extend(tool("o", "mcp__tj__overview_update", ""));
        records.push(event(AgentEvent::TextDelta(" still two".into())));
        records.extend(tool("t", "Bash", "output"));
        records.push(event(AgentEvent::TextDelta("three".into())));
        records.push(event(AgentEvent::Compacted { pre_tokens: None, manual: true }));
        records.push(event(AgentEvent::TextDelta("four".into())));
        records.push(turn_over());
        records.push(event(AgentEvent::TextStarted));
        records.push(event(AgentEvent::CommandOutput { command: "cost".into(), text: "six".into() }));
        records.push(event(AgentEvent::CommandOutput { command: "cost".into(), text: " ".into() }));
        records.push(request("p", "ExitPlanMode", json!({"plan": "seven"})));
        records.push(request("bash", "Bash", json!({"command": "ls"})));
        records.push(request("q", "AskUserQuestion", question));
        records.push(request("none", "AskUserQuestion", json!({"questions": []})));
        records.push(Record::Decision { request_id: "q".into(), outcome: "Answered: A".into() });
        records.push(event(AgentEvent::ConversationReset));
        records.push(event(AgentEvent::TextDelta("nine\n\n## 80/20\nResult: ten".into())));
        records.push(prompt("eleven"));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        write(&path, &records);
        let indexed = crate::search::tests::texts(&path);
        let (thread, mut cx) = open(&records, cx);
        let shown = thread.read_with(&cx, row_texts);
        let words = |texts: &[(bool, String)]| -> Vec<(bool, String)> {
            texts.iter().map(|(you, t)| (*you, t.split_whitespace().collect::<Vec<_>>().join(" "))).collect()
        };
        assert_eq!(words(&indexed), words(&shown));
        assert_eq!(shown.len(), 10);

        // A question's answer is marked in its card.
        thread.update_in(&mut cx, |t, window, cx| t.show_found("answered", 7, window, cx));
        settle(&mut cx);
        let row = thread.read_with(&cx, |t, _| {
            t.rows
                .iter()
                .position(|r| matches!(r, Row::Approval(ApprovalRow { kind: ApprovalKind::Question(_), .. })))
                .unwrap()
        });
        assert_eq!(at(&thread, &mut cx), found(row, "Answered", "1 of 1"));
    }

    /// Checks the index against the thread view on the transcripts in `TJ_SEARCH_THREADS`, which
    /// are only read: every message must be in the row it opens on. Prints counts, no text.
    #[gpui_kit::test]
    #[ignore = "reads real transcripts named by TJ_SEARCH_THREADS"]
    fn index_matches_the_view_on_real_transcripts(cx: &mut TestAppContext) {
        let dir = std::env::var("TJ_SEARCH_THREADS").expect("TJ_SEARCH_THREADS");
        let (_, mut cx) = open(&[], cx);
        let (mut files, mut miscounted, mut messages, mut words, mut lost, mut hidden) = (0, 0, 0, 0, 0, 0);
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|e| e != "jsonl") {
                continue;
            }
            let records = crate::store::read_transcript(&path);
            let thread = cx.update(|window, cx| {
                cx.new(|cx| {
                    let mut t = ThreadView::open(ThreadSetup::default(), Backend::Scripted(Vec::new()), window, cx);
                    t.replay(records, cx);
                    t
                })
            });
            cx.run_until_parked();
            let (indexed, shown) = (crate::search::tests::texts(&path), thread.read_with(&cx, row_texts));
            files += 1;
            miscounted +=
                usize::from(indexed.len() != shown.len() || indexed.iter().zip(&shown).any(|((a, _), (b, _))| a != b));
            for ((_, indexed), (_, shown)) in indexed.iter().zip(&shown) {
                messages += 1;
                let split =
                    |t: &str| t.split_whitespace().map(str::to_string).collect::<std::collections::HashSet<_>>();
                let (indexed, shown_words) = (split(indexed), split(shown));
                words += indexed.len();
                lost += indexed.iter().filter(|w| !shown.contains(w.as_str())).count();
                hidden += shown_words.difference(&indexed).count();
            }
        }
        println!(
            "{files} files, {miscounted} miscounted; {messages} messages, {words} words, {lost} not in their row, \
             {hidden} shown but not indexed alike"
        );
        assert_eq!(miscounted, 0);
    }
}
