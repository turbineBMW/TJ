//! The usage history, in a modal over most of the window: cost and tokens by day over the last 7, 30
//! or 90 days, for every project and account ([`crate::usage_history`]). Bars are split by project,
//! account or model, with the same split as a table under them. There's one view, so opening it
//! again finds it as it was left.
//!
//! The logs are read when the modal opens, on refresh, and twice a day while TJ runs, so
//! Claude Code never deletes one TJ hasn't read.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use chrono::{Local, NaiveDate};
use gpui_kit::assets::IconName;
use gpui_kit::base::{h_flex, v_flex};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    menu::{DropdownMenu as _, PopupMenuItem},
};
use gpui_kit::{TestSupportExt as _, prelude::FluentBuilder as _, *};

use crate::store::Paths;
use crate::usage_history::{self, Day, Measure, Query, Report, SERIES, Snapshot, Split, Total};

pub const CONTEXT: &str = "UsageHistory";
const RANGES: [usize; 3] = [7, 30, 90];
/// Opening it again reads the logs again if they were last read longer ago than this.
const FRESH: Duration = Duration::from_secs(60);
/// The logs are read at least this often while TJ runs. Claude Code keeps them for weeks.
const CATCH_UP: Duration = Duration::from_secs(12 * 60 * 60);
const CATCH_UP_POWER_SAVER: Duration = Duration::from_secs(3 * 24 * 60 * 60);
/// Leave starting up, or waking up, alone.
const CATCH_UP_DELAY: Duration = Duration::from_secs(10 * 60);

const PLOT_HEIGHT: f32 = 200.0;
const AXIS_WIDTH: f32 = 56.0;
/// Room above the highest gridline for its label.
const PLOT_TOP: f32 = 8.0;
/// The table leaves out the kinds of tokens in a pane narrower than this.
const WIDE: f32 = 820.0;
/// The body's children before the table's first row: the totals, chart, day, legend, note and
/// table header.
const BEFORE_ROWS: usize = 6;

gpui_kit::actions!(
    usage_history,
    [
        PreviousDay,
        NextDay,
        FirstDay,
        LastDay,
        PreviousRow,
        NextRow,
        FilterToRow,
        ClearSelection,
        ShowWeek,
        ShowMonth,
        ShowQuarter,
        ToggleMeasure,
        NextSplit,
        NextAccount,
        NextProject,
        RefreshUsage
    ]
);

/// The modal's own keys.
pub fn bindings() -> Vec<KeyBinding> {
    let cx = Some(CONTEXT);
    vec![
        KeyBinding::new("left", PreviousDay, cx),
        KeyBinding::new("right", NextDay, cx),
        KeyBinding::new("home", FirstDay, cx),
        KeyBinding::new("end", LastDay, cx),
        KeyBinding::new("up", PreviousRow, cx),
        KeyBinding::new("down", NextRow, cx),
        KeyBinding::new("enter", FilterToRow, cx),
        KeyBinding::new("escape", ClearSelection, cx),
        KeyBinding::new("alt-1", ShowWeek, cx),
        KeyBinding::new("alt-2", ShowMonth, cx),
        KeyBinding::new("alt-3", ShowQuarter, cx),
        KeyBinding::new("alt-t", ToggleMeasure, cx),
        KeyBinding::new("alt-s", NextSplit, cx),
        KeyBinding::new("alt-a", NextAccount, cx),
        KeyBinding::new("alt-p", NextProject, cx),
        KeyBinding::new("alt-r", RefreshUsage, cx),
    ]
}

/// The one view, made by [`init`].
struct Shared(Entity<UsageView>);

impl Global for Shared {}

/// Make the view, and with `catch_up`, read the logs now and then whether or not it's on show.
pub fn init(paths: Paths, home: PathBuf, catch_up: bool, cx: &mut App) {
    let view = cx.new(|cx| UsageView::new(paths, home, catch_up, cx));
    cx.set_global(Shared(view));
}

pub fn shared(cx: &App) -> Option<Entity<UsageView>> {
    cx.try_global::<Shared>().map(|shared| shared.0.clone())
}

pub struct UsageView {
    paths: Paths,
    home: PathBuf,
    snapshot: Option<Snapshot>,
    /// What's shown of it, kept until something changes.
    report: Option<Report>,
    query: Query,
    /// The day picked with the keyboard or a click.
    day: Option<NaiveDate>,
    hovered: Option<NaiveDate>,
    /// The picked line of the table, by key.
    row: Option<String>,
    scanning: bool,
    scanned: Option<Instant>,
    error: Option<String>,
    scroll: ScrollHandle,
    focus: FocusHandle,
    _catch_up: Option<Task<()>>,
}

fn today() -> NaiveDate {
    Local::now().date_naive()
}

impl UsageView {
    fn new(paths: Paths, home: PathBuf, catch_up: bool, cx: &mut Context<Self>) -> Self {
        let query = Query {
            last: today(),
            days: 90,
            split: Split::Project,
            measure: Measure::Cost,
            filters: Default::default(),
        };
        Self {
            _catch_up: catch_up.then(|| Self::catch_up(paths.clone(), cx)),
            paths,
            home,
            snapshot: None,
            report: None,
            query,
            day: None,
            hovered: None,
            row: None,
            scanning: false,
            scanned: None,
            error: None,
            scroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
        }
    }

    /// Sleep until the logs are due, rather than look at them now and then.
    fn catch_up(paths: Paths, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                let every = |cx: &App| match crate::power_profile::power_saver(cx) {
                    true => CATCH_UP_POWER_SAVER,
                    false => CATCH_UP,
                };
                let due_in = |every: Duration| every.saturating_sub(usage_history::age(&paths).unwrap_or(every));
                let wait = due_in(cx.update(|cx| every(cx))).max(CATCH_UP_DELAY);
                cx.background_executor().timer(wait).await;
                // Opening the modal may have read them meanwhile.
                if !due_in(cx.update(|cx| every(cx))).is_zero() {
                    continue;
                }
                if this.update(cx, |this, cx| this.refresh(cx)).is_err() {
                    break;
                }
            }
        })
    }

    pub fn title(&self) -> String {
        "Usage history".into()
    }

    /// The modal opened: focus it, and read what the logs gained.
    pub fn shown(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        if self.scanned.is_none_or(|at| at.elapsed() >= FRESH) {
            self.refresh(cx);
        }
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.scanning, true) {
            return;
        }
        let (paths, home) = (self.paths.clone(), self.home.clone());
        let scan = cx.background_executor().spawn(async move { usage_history::scan(&paths, &home) });
        cx.spawn(async move |this, cx| {
            let result = scan.await;
            let _ = this.update(cx, |this, cx| {
                this.scanning = false;
                this.scanned = Some(Instant::now());
                match result {
                    Ok(snapshot) => {
                        this.error = None;
                        this.snapshot = Some(snapshot);
                    }
                    Err(err) => this.error = Some(format!("Couldn't read the usage history: {err:#}")),
                }
                this.changed(cx);
            });
        })
        .detach();
        cx.notify();
    }

    /// Work the numbers out again, at the prices known now.
    fn changed(&mut self, cx: &mut Context<Self>) {
        self.query.last = today();
        self.report = self.snapshot.as_ref().map(|snapshot| Report::new(snapshot, &self.query));
        if let Some(report) = &self.report {
            self.day = self.day.filter(|day| report.days.iter().any(|d| d.day == *day));
            self.row = self.row.take().filter(|row| report.ranked.iter().any(|r| r.key == *row));
        }
        self.hovered = None;
        cx.notify();
    }

    fn set_range(&mut self, days: usize, cx: &mut Context<Self>) {
        self.query.days = days;
        self.changed(cx);
    }

    fn set_measure(&mut self, measure: Measure, cx: &mut Context<Self>) {
        self.query.measure = measure;
        self.changed(cx);
    }

    fn set_split(&mut self, split: Split, cx: &mut Context<Self>) {
        self.query.split = split;
        self.row = None;
        self.changed(cx);
    }

    fn set_filter(&mut self, split: Split, key: Option<String>, cx: &mut Context<Self>) {
        self.query.filters[split as usize] = key;
        self.changed(cx);
    }

    /// Filter to the next project or account, then to all of them again.
    fn next_filter(&mut self, split: Split, cx: &mut Context<Self>) {
        let Some(snapshot) = &self.snapshot else { return };
        let entries = snapshot.entries(split);
        let next = match &self.query.filters[split as usize] {
            Some(key) => entries.iter().position(|e| e.key == *key).map_or(0, |ix| ix + 1),
            None => 0,
        };
        let key = entries.get(next).map(|e| e.key.clone());
        self.set_filter(split, key, cx);
    }

    /// Filter to the picked line of the table, or stop filtering to it.
    fn filter_to_row(&mut self, cx: &mut Context<Self>) {
        let (split, Some(row)) = (self.query.split, self.row.clone()) else { return };
        let filtered = self.query.filters[split as usize].as_ref() == Some(&row);
        self.set_filter(split, (!filtered).then_some(row), cx);
    }

    /// Let go of the picked day, or if there's none, of the filters. False if there's neither.
    fn clear(&mut self, cx: &mut Context<Self>) -> bool {
        if self.day.take().is_none() {
            if self.query.filters.iter().all(Option::is_none) {
                return false;
            }
            self.query.filters = Default::default();
        }
        self.changed(cx);
        true
    }

    fn step_day(&mut self, step: i64, cx: &mut Context<Self>) {
        let Some(report) = &self.report else { return };
        let last = report.days.len() as i64 - 1;
        let at = self.day.and_then(|day| report.days.iter().position(|d| d.day == day));
        // The first step picks today.
        let next = at.map_or(last, |at| (at as i64).saturating_add(step).clamp(0, last));
        self.day = report.days.get(next as usize).map(|d| d.day);
        self.hovered = None;
        cx.notify();
    }

    fn step_row(&mut self, step: isize, cx: &mut Context<Self>) {
        let Some(report) = self.report.as_ref().filter(|r| !r.ranked.is_empty()) else { return };
        let at = self.row.as_ref().and_then(|row| report.ranked.iter().position(|r| r.key == *row));
        // Up from the first line goes back to the chart.
        if at == Some(0) && step < 0 {
            self.row = None;
            self.scroll.scroll_to_item(0);
            return cx.notify();
        }
        let next = at.map_or(0, |at| at.saturating_add_signed(step).min(report.ranked.len() - 1));
        self.row = Some(report.ranked[next].key.clone());
        self.scroll.scroll_to_item(BEFORE_ROWS + next);
        cx.notify();
    }

    // ---------- rendering ----------

    fn render_header(&self, c: &Colors, cx: &mut Context<Self>) -> impl IntoElement {
        let since = self.report.as_ref().and_then(|r| r.since);
        let status = match (&self.error, since) {
            (Some(error), _) => error.clone(),
            (None, _) if self.scanning && self.snapshot.is_none() => {
                "Reading the session logs. The first time takes a few seconds.".into()
            }
            (None, Some(since)) => format!("This computer, with data since {}", since.format("%b %-d, %Y")),
            (None, None) => "This computer, no data yet".into(),
        };
        h_flex()
            .flex_none()
            .pl_4()
            // Clear of the modal's close button.
            .pr(px(44.))
            .py_2p5()
            .gap_3()
            .border_b_1()
            .border_color(c.border)
            .child(Icon::new(IconName::ChartColumn).text_color(c.accent))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(self.title()))
                    .child(
                        div()
                            .text_xs()
                            .text_color(if self.error.is_some() { c.danger } else { c.muted })
                            .line_clamp(2)
                            .child(status),
                    ),
            )
            .child(
                Button::new("usage-refresh")
                    .small()
                    .ghost()
                    .icon(IconName::RefreshCw)
                    .label(if self.scanning { "Reading…" } else { "Refresh" })
                    .tooltip("Read what the session logs gained  (Alt+R)")
                    .disabled(self.scanning)
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            )
    }

    /// A labelled row of buttons, one of them on.
    fn choices<T: Copy + PartialEq + 'static>(
        &self,
        name: &'static str,
        keys: &'static str,
        options: &[(T, &'static str)],
        current: T,
        set: fn(&mut Self, T, &mut Context<Self>),
        cx: &mut Context<Self>,
    ) -> Div {
        h_flex().flex_none().gap_0p5().children(options.iter().map(|&(option, label)| {
            Button::new(SharedString::from(format!("usage-{name}-{label}")))
                .small()
                .ghost()
                .label(label)
                .tooltip(keys)
                .selected(option == current)
                .on_click(cx.listener(move |this, _, _, cx| set(this, option, cx)))
        }))
    }

    fn filter_menu(&self, split: Split, all: &'static str, keys: &'static str, cx: &mut Context<Self>) -> AnyElement {
        let entries = self.snapshot.as_ref().map(|s| s.entries(split).to_vec()).unwrap_or_default();
        let current = self.query.filters[split as usize].clone();
        let label = match &current {
            Some(key) => entries.iter().find(|e| e.key == *key).map_or_else(|| key.clone(), |e| e.label.clone()),
            None => all.to_string(),
        };
        let this = cx.entity();
        Button::new(SharedString::from(format!("usage-filter-{all}")))
            .small()
            .outline()
            .child(
                h_flex()
                    .gap_1()
                    .child(div().max_w(px(180.)).truncate().child(label))
                    .child(Icon::new(IconName::ChevronDown).xsmall().text_color(cx.theme().muted_foreground)),
            )
            .selected(current.is_some())
            .tooltip(keys)
            .dropdown_menu(move |menu, _, _| {
                let item = |label: &str, key: Option<String>| {
                    let this = this.clone();
                    PopupMenuItem::new(label.to_string())
                        .checked(current == key)
                        .on_click(move |_, _, cx| this.update(cx, |v, cx| v.set_filter(split, key.clone(), cx)))
                };
                let menu = menu.min_w(px(240.)).max_h(px(420.)).scrollable(true).item(item(all, None));
                entries.iter().fold(menu, |menu, e| menu.item(item(&e.label, Some(e.key.clone()))))
            })
            .into_any_element()
    }

    fn render_controls(&self, c: &Colors, cx: &mut Context<Self>) -> impl IntoElement {
        let model = self.query.filters[Split::Model as usize].clone();
        h_flex()
            .flex_none()
            .flex_wrap()
            .px_4()
            .py_2()
            .gap_x_4()
            .gap_y_1()
            .border_b_1()
            .border_color(c.border)
            .child(self.choices(
                "range",
                "Alt+1, Alt+2, Alt+3",
                &[(RANGES[0], "7 days"), (RANGES[1], "30 days"), (RANGES[2], "90 days")],
                self.query.days,
                Self::set_range,
                cx,
            ))
            .child(self.choices(
                "measure",
                "Alt+T",
                &[(Measure::Cost, "Cost"), (Measure::Tokens, "Tokens")],
                self.query.measure,
                Self::set_measure,
                cx,
            ))
            .child(self.choices(
                "split",
                "Split the bars and the table  (Alt+S)",
                &[(Split::Project, "By project"), (Split::Account, "By account"), (Split::Model, "By model")],
                self.query.split,
                Self::set_split,
                cx,
            ))
            .child(
                h_flex()
                    .flex_none()
                    .gap_1p5()
                    .child(self.filter_menu(Split::Account, "All accounts", "Next account  (Alt+A)", cx))
                    .child(self.filter_menu(Split::Project, "All projects", "Next project  (Alt+P)", cx))
                    .when_some(model, |el, model| {
                        el.child(
                            Button::new("usage-filter-model")
                                .small()
                                .outline()
                                .selected(true)
                                .icon(IconName::X)
                                .label(usage_history::model_name(&model))
                                .tooltip("Show every model  (Escape)")
                                .on_click(cx.listener(|this, _, _, cx| this.set_filter(Split::Model, None, cx))),
                        )
                    }),
            )
    }

    fn render_totals(&self, report: &Report, c: &Colors) -> AnyElement {
        let measure = self.query.measure;
        let used = report.days.iter().filter(|d| !d.total.is_empty()).count().max(1);
        let average = match measure {
            Measure::Cost if report.total.is_unpriced() => "unpriced".into(),
            Measure::Cost => dollars(report.total.cost / used as f64),
            Measure::Tokens => compact(report.total.tokens.total() as f64 / used as f64),
        };
        let busiest = report.days.iter().max_by(|a, b| a.total.value(measure).total_cmp(&b.total.value(measure)));
        let busiest = busiest.filter(|d| d.total.value(measure) > 0.0);
        let tile = |label: &str, value: String, note: String| {
            v_flex()
                .flex_1()
                .min_w(px(100.))
                .child(div().text_xs().text_color(c.muted).child(label.to_string()))
                .child(div().text_xl().font_weight(FontWeight::SEMIBOLD).whitespace_nowrap().child(value))
                .child(div().text_xs().text_color(c.muted).child(note))
        };
        let (cost, cost_note) = match report.total {
            total if total.is_unpriced() => ("unpriced".into(), "no known price"),
            total if total.unpriced > 0 => (dollars(total.cost), "list prices, some unpriced"),
            total => (dollars(total.cost), "at API list prices"),
        };
        let tokens = &report.total.tokens;
        let cached = tokens.cache_read as f64 / tokens.prompt().max(1) as f64 * 100.0;
        h_flex()
            .flex_none()
            .items_start()
            .flex_wrap()
            .px_4()
            .pt_4()
            .gap_4()
            .child(tile("Estimated cost", cost, cost_note.into()))
            .child(tile("Tokens", compact(tokens.total() as f64), format!("{cached:.0}% read from cache")))
            .child(tile("Output tokens", compact(tokens.output as f64), "thinking included".into()))
            .child(tile("Average day", average, format!("{used} day{} with use", if used == 1 { "" } else { "s" })))
            .child(tile(
                "Busiest day",
                busiest.map_or_else(|| "–".into(), |d| value_text(&d.total, measure)),
                busiest.map_or_else(String::new, |d| d.day.format("%a, %b %-d").to_string()),
            ))
            .into_any_element()
    }

    fn render_chart(&self, report: &Report, c: &Colors, cx: &mut Context<Self>) -> AnyElement {
        let measure = self.query.measure;
        let ticks = ticks(report.days.iter().map(|d| d.total.value(measure)).fold(0.0, f64::max));
        let top = *ticks.last().unwrap_or(&1.0);
        let y = |value: f64| (value / top) as f32 * PLOT_HEIGHT;
        let stack = stack_order(report);
        let picked = self.hovered.or(self.day);
        let days = report.days.len();
        let label_every = match days {
            0..=7 => 1,
            8..=30 => 5,
            _ => 14,
        };
        let gridlines = ticks.iter().map(|tick| {
            div()
                .absolute()
                .left_0()
                .right_0()
                .bottom(px(y(*tick)))
                .h(px(1.))
                .bg(if *tick == 0.0 { c.axis } else { c.border })
                .into_any_element()
        });
        let axis = ticks.iter().map(|tick| {
            let text = match measure {
                Measure::Cost => axis_dollars(*tick, top),
                Measure::Tokens => compact(*tick),
            };
            div()
                .absolute()
                .right_2()
                .bottom(px(y(*tick) - 8.))
                .h(px(16.))
                .line_height(px(16.))
                .text_xs()
                .text_color(c.muted)
                .child(text)
        });
        let columns = report.days.iter().map(|day| {
            let date = day.day;
            div()
                .id(SharedString::from(format!("usage-day-{date}")))
                .test_support()
                .flex_1()
                .min_w_0()
                .h_full()
                .px(px(1.))
                .flex()
                .flex_col()
                .justify_end()
                .items_center()
                .when(picked == Some(date), |el| el.bg(c.fg.opacity(0.10)))
                .on_hover(cx.listener(move |this, on: &bool, _, cx| {
                    if *on {
                        this.hovered = Some(date);
                    } else if this.hovered == Some(date) {
                        this.hovered = None;
                    }
                    cx.notify();
                }))
                .on_click(cx.listener(move |this, _, window, cx| {
                    window.focus(&this.focus, cx);
                    this.day = (this.day != Some(date)).then_some(date);
                    cx.notify();
                }))
                .children(bar(day, &stack, measure, y, c))
        });
        let labels = report.days.iter().enumerate().map(|(ix, day)| {
            let shown = ix % label_every == 0 && (days <= 7 || ix + 3 <= days);
            let format = if days <= 7 { "%a %-d" } else { "%b %-d" };
            div()
                .flex_1()
                .min_w_0()
                .relative()
                .h(px(18.))
                .when(shown && days <= 7, |el| el.flex().justify_center())
                .when(shown, |el| {
                    el.child(
                        div()
                            .when(days > 7, |el| el.absolute().left_0())
                            .whitespace_nowrap()
                            .text_xs()
                            .text_color(c.muted)
                            .child(day.day.format(format).to_string()),
                    )
                })
        });
        v_flex()
            .flex_none()
            .px_4()
            .pt_4()
            .child(
                h_flex()
                    .items_start()
                    .h(px(PLOT_HEIGHT + PLOT_TOP))
                    .pt(px(PLOT_TOP))
                    .child(div().flex_none().relative().w(px(AXIS_WIDTH)).h(px(PLOT_HEIGHT)).children(axis))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .relative()
                            .h(px(PLOT_HEIGHT))
                            .children(gridlines)
                            .child(div().absolute().inset_0().flex().flex_row().children(columns)),
                    ),
            )
            .child(h_flex().pt_1().pl(px(AXIS_WIDTH)).children(labels))
            .into_any_element()
    }

    /// The picked day's exact numbers, or how to pick one. Always as tall, so nothing under it moves.
    fn render_day(&self, day: Option<&Day>, c: &Colors) -> AnyElement {
        let line = h_flex().flex_none().flex_wrap().min_h(px(24.)).px_4().pt_2().gap_x_3().text_sm();
        let Some(day) = day else {
            return line
                .text_color(c.muted)
                .child("Whole range. Hover a day, or pick one with ← and →, for its numbers.")
                .into_any_element();
        };
        let tokens = &day.total.tokens;
        let part = |name: &str, count: u64| {
            div().text_xs().text_color(c.muted).whitespace_nowrap().child(format!("{name} {}", grouped(count)))
        };
        line.id("usage-day")
            .test_support()
            .child(div().font_weight(FontWeight::SEMIBOLD).child(day.day.format("%A, %B %-d").to_string()))
            .map(|el| match day.total.is_empty() {
                true => el.child(div().text_color(c.muted).child("Nothing recorded")),
                false => el
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(cost_text(&day.total)))
                    .child(div().child(format!("{} tokens", grouped(tokens.total()))))
                    .child(part("input", tokens.input))
                    .child(part("output", tokens.output))
                    .child(part("cache read", tokens.cache_read))
                    .child(part("cache write", tokens.cache_write + tokens.cache_write_hour)),
            })
            .into_any_element()
    }

    /// The colours, each with its number for the picked day or the range.
    fn render_legend(&self, report: &Report, day: Option<&Day>, c: &Colors) -> AnyElement {
        let measure = self.query.measure;
        let mut other = Total::default();
        let mut others = 0;
        for ranked in report.ranked.iter().filter(|r| r.slot.is_none()) {
            other.merge(&ranked.total);
            others += 1;
        }
        let item = |color: Hsla, label: String, total: &Total| {
            h_flex()
                .gap_1p5()
                .text_xs()
                .child(div().flex_none().size(px(10.)).rounded(px(2.)).bg(color))
                .child(div().max_w(px(200.)).truncate().text_color(c.muted).child(label))
                .child(div().whitespace_nowrap().child(match total.is_empty() {
                    true => "–".into(),
                    false => value_text(total, measure),
                }))
        };
        let named = report.ranked.iter().filter_map(|r| {
            let slot = r.slot?;
            Some(item(c.series[slot], r.label.clone(), day.map_or(&r.total, |d| &d.slots[slot])))
        });
        h_flex()
            .flex_none()
            .flex_wrap()
            .px_4()
            .pt_2()
            .gap_x_4()
            .gap_y_1()
            .children(named)
            .when(others > 0, |el| {
                let total = day.map_or(&other, |d| &d.slots[SERIES]);
                el.child(item(c.other, format!("Other ({others})"), total))
            })
            .into_any_element()
    }

    fn render_note(&self, report: &Report, c: &Colors) -> AnyElement {
        let unpriced = (!report.unpriced.is_empty()).then(|| {
            format!(
                "{} tokens have no known price and are left out of the costs: {}.",
                compact(report.total.unpriced as f64),
                report.unpriced.join(", ")
            )
        });
        v_flex()
            .flex_none()
            .px_4()
            .pt_3()
            .gap_1()
            .text_xs()
            .text_color(c.muted)
            .children(unpriced.map(|text| {
                h_flex()
                    .id("usage-unpriced")
                    .test_support()
                    .gap_1p5()
                    .text_color(c.fg)
                    .child(Icon::new(IconName::TriangleAlert).xsmall().text_color(c.warning))
                    .child(div().min_w_0().child(text))
            }))
            .child(
                "Costs are estimates at API list prices. A subscription isn't charged this way. Antigravity isn't \
                 included: its logs have no token counts TJ can read.",
            )
            .into_any_element()
    }

    fn render_table_header(&self, wide: bool, c: &Colors) -> AnyElement {
        let name = match self.query.split {
            Split::Project => "Project",
            Split::Account => "Account",
            Split::Model => "Model",
        };
        let row = h_flex().flex_none().mx_4().mt_4().px_2().py_1().gap_2().text_xs().text_color(c.muted).border_b_1();
        cells(row.border_color(c.border), div().child(name).into_any_element(), Cells::HEAD.map(Into::into), wide)
            .into_any_element()
    }

    fn render_rows(&self, report: &Report, wide: bool, c: &Colors, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let measure = self.query.measure;
        let all = report.total.value(measure);
        let row = |ranked: &usage_history::Ranked| {
            let key = ranked.key.clone();
            let total = &ranked.total;
            let picked = self.row.as_ref() == Some(&key);
            let filtered = self.query.filters[self.query.split as usize].as_ref() == Some(&key);
            let share = match all > 0.0 && !(measure == Measure::Cost && total.is_unpriced()) {
                true => format!("{:.1}%", total.value(measure) / all * 100.0),
                false => "–".into(),
            };
            let tokens = &total.tokens;
            let numbers = [
                cost_text(total),
                share,
                compact(tokens.total() as f64),
                compact(tokens.input as f64),
                compact(tokens.output as f64),
                compact(tokens.cache_read as f64),
                compact((tokens.cache_write + tokens.cache_write_hour) as f64),
            ];
            let name = h_flex()
                .gap_2()
                .min_w_0()
                .child(
                    div()
                        .flex_none()
                        .size(px(10.))
                        .rounded(px(2.))
                        .bg(ranked.slot.map_or(c.other, |slot| c.series[slot])),
                )
                .child(div().min_w_0().truncate().child(ranked.label.clone()))
                .when(filtered, |el| el.child(Icon::new(IconName::ListFilter).xsmall().text_color(c.accent)));
            let line = h_flex()
                .flex_none()
                .id(SharedString::from(format!("usage-row-{key}")))
                .mx_4()
                .px_2()
                .py_1()
                .gap_2()
                .rounded_md()
                .text_sm()
                .cursor_pointer()
                .hover(|el| el.bg(c.hover))
                .when(picked, |el| el.bg(c.picked))
                .on_click(cx.listener(move |this, _, window, cx| {
                    window.focus(&this.focus, cx);
                    this.row = Some(key.clone());
                    this.filter_to_row(cx);
                }));
            cells(line, name.into_any_element(), numbers, wide).into_any_element()
        };
        report.ranked.iter().map(row).collect()
    }

    fn render_keys(&self, c: &Colors) -> impl IntoElement {
        let keys = [
            ("← →", "day"),
            ("↑ ↓", "row"),
            ("Enter", "filter to row"),
            ("Esc", "clear, then close"),
            ("Alt+1 2 3", "range"),
            ("Alt+T", "cost or tokens"),
            ("Alt+S", "split"),
            ("Alt+A", "account"),
            ("Alt+P", "project"),
            ("Alt+R", "refresh"),
        ];
        h_flex()
            .flex_none()
            .flex_wrap()
            .px_4()
            .py_1p5()
            .gap_x_3()
            .border_t_1()
            .border_color(c.border)
            .text_xs()
            .text_color(c.muted)
            .children(keys.map(|(key, does)| {
                h_flex().gap_1().whitespace_nowrap().child(div().text_color(c.fg).child(key)).child(does)
            }))
    }
}

impl Focusable for UsageView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for UsageView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Drawn without having been opened (the picture test).
        if self.snapshot.is_none() && self.error.is_none() && !self.scanning {
            self.refresh(cx);
        }
        let c = Colors::new(cx);
        let body = v_flex().id("usage-body").track_scroll(&self.scroll).flex_1().min_h_0().overflow_y_scroll().pb_4();
        let body = match &self.report {
            Some(report) if report.since.is_some() => {
                let picked = self.hovered.or(self.day);
                let day = picked.and_then(|day| report.days.iter().find(|d| d.day == day));
                // As laid out last time; none yet the first time.
                let width = f32::from(self.scroll.bounds().size.width);
                let wide = width == 0.0 || width >= WIDE;
                body.child(self.render_totals(report, &c))
                    .child(self.render_chart(report, &c, cx))
                    .child(self.render_day(day, &c))
                    .child(self.render_legend(report, day, &c))
                    .child(self.render_note(report, &c))
                    .child(self.render_table_header(wide, &c))
                    .children(self.render_rows(report, wide, &c, cx))
            }
            report => body.items_center().justify_center().text_sm().text_color(c.muted).child(match report {
                Some(_) => "No use recorded. Claude Code and Codex sessions show here once they've run.",
                None if self.error.is_some() => "",
                None => "Reading the session logs…",
            }),
        };
        div()
            .id("usage-history")
            .test_support()
            .key_context(CONTEXT)
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .rounded(cx.theme().radius_lg)
            .overflow_hidden()
            .bg(c.bg)
            .text_color(c.fg)
            // Its shortcut closes it too.
            .on_action(|_: &crate::workspace::OpenUsage, window, cx| window.close_dialog(cx))
            .on_action(cx.listener(|this, _: &PreviousDay, _, cx| this.step_day(-1, cx)))
            .on_action(cx.listener(|this, _: &NextDay, _, cx| this.step_day(1, cx)))
            .on_action(cx.listener(|this, _: &FirstDay, _, cx| {
                this.step_day(0, cx);
                this.step_day(i64::MIN / 2, cx)
            }))
            .on_action(cx.listener(|this, _: &LastDay, _, cx| this.step_day(i64::MAX / 2, cx)))
            .on_action(cx.listener(|this, _: &PreviousRow, _, cx| this.step_row(-1, cx)))
            .on_action(cx.listener(|this, _: &NextRow, _, cx| this.step_row(1, cx)))
            .on_action(cx.listener(|this, _: &FilterToRow, _, cx| this.filter_to_row(cx)))
            .on_action(cx.listener(|this, _: &ClearSelection, _, cx| {
                if !this.clear(cx) {
                    cx.propagate()
                }
            }))
            .on_action(cx.listener(|this, _: &ShowWeek, _, cx| this.set_range(RANGES[0], cx)))
            .on_action(cx.listener(|this, _: &ShowMonth, _, cx| this.set_range(RANGES[1], cx)))
            .on_action(cx.listener(|this, _: &ShowQuarter, _, cx| this.set_range(RANGES[2], cx)))
            .on_action(cx.listener(|this, _: &ToggleMeasure, _, cx| {
                let other = if this.query.measure == Measure::Cost { Measure::Tokens } else { Measure::Cost };
                this.set_measure(other, cx)
            }))
            .on_action(cx.listener(|this, _: &NextSplit, _, cx| {
                this.set_split(Split::ALL[(this.query.split as usize + 1) % Split::ALL.len()], cx)
            }))
            .on_action(cx.listener(|this, _: &NextAccount, _, cx| this.next_filter(Split::Account, cx)))
            .on_action(cx.listener(|this, _: &NextProject, _, cx| this.next_filter(Split::Project, cx)))
            .on_action(cx.listener(|this, _: &RefreshUsage, _, cx| this.refresh(cx)))
            .child(self.render_header(&c, cx))
            .child(self.render_controls(&c, cx))
            .child(body)
            .child(self.render_keys(&c))
    }
}

/// The colour slots from the bottom of a bar up: most first, "Other" on top.
fn stack_order(report: &Report) -> Vec<usize> {
    report.ranked.iter().filter_map(|r| r.slot).chain([SERIES]).collect()
}

/// A day's bar, its parts apart by a gap taken from their own height so the whole stays true.
fn bar(day: &Day, stack: &[usize], measure: Measure, y: impl Fn(f64) -> f32, c: &Colors) -> Option<Div> {
    const GAP: f32 = 2.0;
    let mut parts: Vec<(usize, f32)> =
        stack.iter().map(|slot| (*slot, y(day.slots[*slot].value(measure)))).filter(|(_, h)| *h >= 0.5).collect();
    // Many small parts, or little use on a day, still show.
    if parts.is_empty() && day.total.value(measure) > 0.0 {
        parts = vec![(stack.first().copied().unwrap_or(SERIES), 1.0)];
    }
    let top = parts.len().checked_sub(1)?;
    let bar = v_flex().flex_none().w_full().max_w(px(24.));
    Some(bar.children(parts.into_iter().enumerate().rev().map(|(ix, (slot, height))| {
        let gap = if ix < top && height > 2.0 * GAP { GAP } else { 0.0 };
        div().w_full().mt(px(gap)).h(px(height - gap)).when(ix == top, |el| el.rounded_t(px(height.min(3.0)))).bg(c
            .series
            .get(slot)
            .copied()
            .unwrap_or(c.other))
    })))
}

struct Cells;

impl Cells {
    const HEAD: [&'static str; 7] = ["Est. cost", "Share", "Tokens", "Input", "Output", "Cache read", "Cache write"];
    const WIDTHS: [f32; 7] = [150.0, 56.0, 72.0, 72.0, 72.0, 80.0, 80.0];
}

/// A table line: its name and its numbers, only the first three of them in a narrow pane.
fn cells<E: ParentElement>(line: E, name: AnyElement, numbers: [String; 7], wide: bool) -> E {
    let shown = if wide { numbers.len() } else { 3 };
    line.child(div().flex_1().min_w_0().child(name)).children(
        numbers
            .into_iter()
            .zip(Cells::WIDTHS)
            .take(shown)
            .map(|(text, width)| div().flex_none().w(px(width)).text_right().whitespace_nowrap().child(text)),
    )
}

// ---------- numbers ----------

fn value_text(total: &Total, measure: Measure) -> String {
    match measure {
        Measure::Cost => cost_text(total),
        Measure::Tokens => compact(total.tokens.total() as f64),
    }
}

/// A cost, saying so when some or all of it has no price.
fn cost_text(total: &Total) -> String {
    if total.is_unpriced() {
        "unpriced".into()
    } else if total.unpriced > 0 {
        format!("{} + unpriced", dollars(total.cost))
    } else {
        dollars(total.cost)
    }
}

fn dollars(amount: f64) -> String {
    if amount > 0.0 && amount < 0.01 {
        "<$0.01".into()
    } else if amount < 100.0 {
        format!("${amount:.2}")
    } else {
        format!("${}", grouped(amount.round() as u64))
    }
}

/// An axis is either all cents or all whole dollars.
fn axis_dollars(amount: f64, top: f64) -> String {
    if top < 4.0 { format!("${amount:.2}") } else { format!("${}", grouped(amount.round() as u64)) }
}

/// 1234567 -> "1,234,567"
fn grouped(count: u64) -> String {
    let digits = count.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (ix, digit) in digits.chars().enumerate() {
        if ix > 0 && (digits.len() - ix).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// 1234567 -> "1.2M"
fn compact(count: f64) -> String {
    for (unit, name) in [(1e9, "B"), (1e6, "M"), (1e3, "K")] {
        // What would round up to a thousand of the unit below belongs to this one.
        if count >= unit * 0.9995 {
            let scaled = count / unit;
            let text = if scaled < 99.95 { format!("{scaled:.1}") } else { format!("{scaled:.0}") };
            return format!("{}{name}", text.trim_end_matches(".0"));
        }
    }
    format!("{count:.0}")
}

/// Round numbers for the axis, from 0 to at least `max`.
fn ticks(max: f64) -> Vec<f64> {
    if max <= 0.0 {
        return vec![0.0, 1.0];
    }
    let rough = max / 4.0;
    let unit = 10f64.powf(rough.log10().floor());
    let step = [1.0, 2.0, 5.0, 10.0].into_iter().map(|n| n * unit).find(|step| *step >= rough).unwrap_or(rough);
    let count = (max / step).ceil() as usize;
    (0..=count).map(|n| n as f64 * step).collect()
}

// ---------- colours ----------

struct Colors {
    fg: Hsla,
    muted: Hsla,
    border: Hsla,
    axis: Hsla,
    bg: Hsla,
    hover: Hsla,
    picked: Hsla,
    accent: Hsla,
    danger: Hsla,
    warning: Hsla,
    series: [Hsla; SERIES],
    other: Hsla,
}

impl Colors {
    fn new(cx: &App) -> Self {
        let theme = cx.theme();
        let (ansi, _, _) = crate::terminal::palette(cx);
        let (bg, fg) = (theme.background, theme.foreground);
        Self {
            fg,
            // Some themes' is too faint for the small numbers here.
            muted: readable(theme.muted_foreground, bg, fg, 4.5),
            border: theme.border,
            axis: mix(bg, fg, 0.35),
            bg,
            hover: theme.list_hover,
            picked: theme.list_active,
            accent: theme.primary,
            danger: theme.danger,
            warning: theme.warning,
            series: series_colors(theme.primary, &ansi, bg, fg),
            other: mix(bg, fg, 0.45),
        }
    }
}

fn linear(color: Hsla) -> [f32; 3] {
    let c = Rgba::from(color);
    [c.r, c.g, c.b].map(|v| if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) })
}

fn mix(a: Hsla, b: Hsla, amount: f32) -> Hsla {
    let (a, b) = (Rgba::from(a), Rgba::from(b));
    let part = |a: f32, b: f32| a + (b - a) * amount;
    Rgba { r: part(a.r, b.r), g: part(a.g, b.g), b: part(a.b, b.b), a: 1.0 }.into()
}

fn contrast(a: Hsla, b: Hsla) -> f32 {
    let light = |c: Hsla| {
        let [r, g, b] = linear(c);
        0.2126 * r + 0.7152 * g + 0.0722 * b + 0.05
    };
    let (a, b) = (light(a), light(b));
    a.max(b) / a.min(b)
}

/// `color`, moved toward the text colour until it stands out from the page by `least`.
fn readable(mut color: Hsla, bg: Hsla, fg: Hsla, least: f32) -> Hsla {
    for _ in 0..10 {
        if contrast(color, bg) >= least {
            break;
        }
        color = mix(color, fg, 0.12);
    }
    color
}

fn times(matrix: [[f32; 3]; 3], v: [f32; 3]) -> [f32; 3] {
    matrix.map(|row| row[0] * v[0] + row[1] * v[1] + row[2] * v[2])
}

/// How far apart two colours look (OKLab, times 100), to the kind of colour vision that tells
/// them apart least. Full colour vision has to see them about twice as far apart, since it's
/// the one that expects to go by hue.
fn apart(a: Hsla, b: Hsla) -> f32 {
    // Machado, Oliveira and Fernandes (2009), complete protanopia and deuteranopia.
    const PROTAN: [[f32; 3]; 3] =
        [[0.152286, 1.052583, -0.204868], [0.114503, 0.786281, 0.099216], [-0.003882, -0.048116, 1.051998]];
    const DEUTAN: [[f32; 3]; 3] =
        [[0.367322, 0.860646, -0.227968], [0.280085, 0.672501, 0.047413], [-0.011820, 0.042940, 0.968881]];
    fn oklab(rgb: [f32; 3]) -> [f32; 3] {
        const LMS: [[f32; 3]; 3] = [
            [0.412_221_46, 0.536_332_55, 0.051_445_995],
            [0.211_903_5, 0.680_699_5, 0.107_396_96],
            [0.088_302_46, 0.281_718_85, 0.629_978_7],
        ];
        const LAB: [[f32; 3]; 3] = [
            [0.210_454_26, 0.793_617_8, -0.004_072_047],
            [1.977_998_5, -2.428_592_2, 0.450_593_7],
            [0.025_904_037, 0.782_771_77, -0.808_675_77],
        ];
        times(LAB, times(LMS, rgb.map(|v| v.clamp(0.0, 1.0))).map(f32::cbrt))
    }
    let distance = |a: [f32; 3], b: [f32; 3]| {
        let (a, b) = (oklab(a), oklab(b));
        100.0 * ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
    };
    let (a, b) = (linear(a), linear(b));
    let seen = |m| distance(times(m, a), times(m, b));
    (distance(a, b) / 2.0).min(seen(PROTAN)).min(seen(DEUTAN))
}

/// A colour for each slot, from the theme's own: its accent, then whichever of its palette stands
/// out most from the ones taken. Any two can meet in a bar. A theme's palette may be near one
/// hue, so paler and stronger versions of its colours are there to fall back on.
fn series_colors(accent: Hsla, ansi: &[Hsla; 16], bg: Hsla, fg: Hsla) -> [Hsla; SERIES] {
    // A mark needs 3:1 against the page to be seen.
    let visible = |color: Hsla| readable(color, bg, fg, 3.0);
    let own = ansi[1..7].iter().chain(&ansi[9..15]).copied();
    let candidates: Vec<(Hsla, f32)> = own
        .flat_map(|color| [(color, 1.0), (mix(color, fg, 0.45), 0.7), (mix(color, bg, 0.35), 0.7)])
        .map(|(color, weight)| (visible(color), weight))
        .collect();
    // A grey accent (the default theme's is near white) would pass for "Other".
    let first = if accent.s < 0.1 { ansi[4] } else { accent };
    let mut series = [visible(first); SERIES];
    for ix in 1..SERIES {
        let score = |(color, weight): &(Hsla, f32)| {
            weight * series[..ix].iter().map(|taken| apart(*taken, *color)).fold(f32::MAX, f32::min)
        };
        if let Some((color, _)) = candidates.iter().max_by(|a, b| score(a).total_cmp(&score(b))) {
            series[ix] = *color;
        }
    }
    series
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use chrono::Local;
    use gpui_kit::component::WindowExt as _;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        AppContext as _, Bounds, HeadlessAppContext, Hsla, Rgba, TestAppContext, VisualTestContext, WindowBounds,
        WindowOptions, bounds, point, px, size,
    };
    use serde_json::json;

    use super::{Colors, UsageView, compact, cost_text, dollars, grouped, shared, ticks, today};
    use crate::store::Paths;
    use crate::usage_history::{Measure, Split, Total};
    use crate::workspace::{Launch, Workspace};

    /// `days` of made-up sessions in five projects, on two Claude accounts and Codex.
    fn write_logs(home: &Path, days: u64) {
        let start = Local::now().to_utc();
        let models = ["claude-opus-5-6", "claude-haiku-5-5", "claude-sonnet-5-6"];
        let projects = ["harbour", "lantern", "orchard", "quarry", "a-project-with-rather-a-long-name", "tide"];
        for (account, dir) in [".claude", ".claude-work"].into_iter().enumerate() {
            std::fs::create_dir_all(home.join(dir)).unwrap();
            std::fs::write(home.join(dir).join(".claude.json"), "{}").unwrap();
            for (p, project) in projects.iter().enumerate().filter(|(p, _)| p % 2 == account) {
                let mut text = String::new();
                for day in (0..days).filter(|d| (d + p as u64) % 7 != 3) {
                    let size = 1 + (day * 37 + p as u64 * 11) % 23;
                    let line = json!({
                        "type": "assistant", "cwd": home.join(project), "timestamp": start - chrono::Days::new(day),
                        "requestId": format!("r{p}-{day}"),
                        "message": {"id": format!("m{p}-{day}"), "model": models[(p + day as usize) % 3], "usage": {
                            "input_tokens": size * 9_000, "output_tokens": size * 21_000,
                            "cache_read_input_tokens": size * 2_000_000, "cache_creation_input_tokens": size * 60_000,
                        }},
                    });
                    text += &format!("{line}\n");
                }
                let file = home.join(dir).join(format!("projects/{project}/s.jsonl"));
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(file, text).unwrap();
            }
        }
        let usage = json!({"input_tokens": 900_000, "cached_input_tokens": 400_000, "output_tokens": 30_000});
        let mut text = String::new();
        for (kind, payload) in [
            ("session_meta", json!({"id": "s", "cwd": home.join("harbour")})),
            ("turn_context", json!({"model": "gpt-6-sol"})),
            ("token_usage_record", json!({"response_id": "a", "usage": usage})),
            ("turn_context", json!({"model": "codex-auto-review"})),
            ("token_usage_record", json!({"response_id": "b", "usage": usage})),
        ] {
            text += &format!("{}\n", json!({"timestamp": start, "type": kind, "payload": payload}));
        }
        std::fs::create_dir_all(home.join(".codex/sessions")).unwrap();
        std::fs::write(home.join(".codex/sessions/rollout.jsonl"), text).unwrap();
    }

    #[gpui_kit::test]
    fn the_usage_history_opens_from_its_shortcut_and_works_from_the_keyboard(cx: &mut TestAppContext) {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        std::fs::create_dir_all(home.join("harbour")).unwrap();
        write_logs(&home, 20);
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::keymap::init(cx);
        });
        let launch = Launch {
            project: Some(home.join("harbour")),
            paths: Some(Paths::in_dir(&home.join("tj"))),
            home: Some(home.clone()),
            shell: Some(alacritty_terminal::tty::Shell::new("sleep".into(), vec!["60".into()])),
            no_summaries: true,
            ..Default::default()
        };
        let (window, _) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds(point(px(0.), px(0.)), size(px(1400.), px(900.))))),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| cx.new(|cx| Workspace::new(launch, window, cx))).unwrap()
        });
        let cx = &mut VisualTestContext::from_window(window, cx);
        cx.update(|window, cx| window.render_frame(cx));
        let view = cx.update(|_, cx| shared(cx).unwrap());
        assert!(view.read_with(cx, |v, _| v.scanned.is_none()), "nothing is read until it's opened");

        cx.dispatch_action(crate::workspace::OpenUsage);
        cx.run_until_parked();
        cx.update(|window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("usage-unpriced").is_some(), "a model without a price is pointed out");
        });
        let report = |cx: &mut VisualTestContext| view.read_with(cx, |v, _| v.report.clone().unwrap());
        assert_eq!((report(cx).days.len(), report(cx).ranked.len()), (90, 6));

        // The range, and a day in it.
        cx.simulate_keystrokes("alt-1");
        assert_eq!(report(cx).days.len(), 7);
        cx.simulate_keystrokes("left left");
        assert_eq!(view.read_with(cx, |v, _| v.day), Some(today() - chrono::Days::new(1)));
        cx.simulate_keystrokes("home");
        assert_eq!(view.read_with(cx, |v, _| v.day), Some(today() - chrono::Days::new(6)));
        cx.simulate_keystrokes("end");
        assert_eq!(view.read_with(cx, |v, _| v.day), Some(today()));
        cx.update(|window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("usage-day").is_some());
        });

        // By account, in tokens, down to the second one; Enter filters to it, everywhere.
        cx.simulate_keystrokes("alt-s alt-t down down");
        let all = report(cx);
        assert_eq!(all.ranked.len(), 3);
        cx.simulate_keystrokes("enter");
        let one = report(cx);
        assert_eq!((one.ranked.len(), one.total), (1, all.ranked[1].total));
        assert_eq!(one.ranked[0].slot, all.ranked[1].slot, "it keeps its colour");
        // Escape lets go of the day, then the filter.
        cx.simulate_keystrokes("escape escape");
        assert_eq!(report(cx).total, all.total);
        cx.simulate_keystrokes("alt-p");
        assert!(report(cx).total.tokens.total() < all.total.tokens.total());

        // Tab doesn't move the focus.
        cx.simulate_keystrokes("tab alt-3");
        assert_eq!(report(cx).days.len(), 90);

        // It covers 80% of the window. Its shortcut closes it, and opens it as it was left; Escape
        // closes it once there's nothing left to clear.
        let open = |cx: &mut VisualTestContext| cx.update(|window, cx| window.has_active_dialog(cx));
        let shown = cx.update(|window, cx| {
            window.render_frame(cx);
            window.try_find("usage-history").unwrap().bounds().size
        });
        assert!(
            (f32::from(shown.width) - 1120.).abs() < 4. && (f32::from(shown.height) - 720.).abs() < 4.,
            "{shown:?}"
        );
        cx.dispatch_action(crate::workspace::OpenUsage);
        assert!(!open(cx));
        cx.dispatch_action(crate::workspace::OpenUsage);
        cx.simulate_keystrokes("alt-2");
        assert!(open(cx));
        assert_eq!(report(cx).days.len(), 30);
        cx.simulate_keystrokes("escape");
        assert!(open(cx), "the project filter goes first");
        cx.simulate_keystrokes("escape");
        assert!(!open(cx));
    }

    #[test]
    fn numbers_as_text() {
        assert_eq!(grouped(1_234_567), "1,234,567");
        assert_eq!(grouped(123), "123");
        assert_eq!(
            ["999", "1K", "1.2K", "1M", "124M", "2.5B"],
            [compact(999.), compact(1_000.), compact(1_234.), compact(999_960.), compact(123_600_000.), compact(2.5e9)]
                .each_ref()
                .map(String::as_str)
        );
        assert_eq!(
            [dollars(0.0), dollars(0.004), dollars(12.345), dollars(1234.5)],
            ["$0.00", "<$0.01", "$12.35", "$1,235"]
        );
        let mut total = Total { cost: 0.0, unpriced: 0, ..Default::default() };
        assert_eq!(cost_text(&total), "$0.00");
        (total.tokens.input, total.unpriced) = (5, 5);
        assert_eq!(cost_text(&total), "unpriced");
        total.tokens.output = 5;
        total.cost = 2.0;
        assert_eq!(cost_text(&total), "$2.00 + unpriced");
        assert_eq!(ticks(37.0), [0., 10., 20., 30., 40.]);
        assert_eq!(ticks(0.0), [0., 1.]);
    }

    /// `TJ_RENDER_DIR=/some/dir TJ_RENDER_THEMES=/a/theme:/another cargo test -- --ignored render_usage`:
    /// draw the view with made-up numbers in each Omarchy theme, as PNGs to look at.
    #[test]
    #[ignore = "writes pictures to look at"]
    fn render_usage_history() {
        let out = PathBuf::from(std::env::var_os("TJ_RENDER_DIR").expect("TJ_RENDER_DIR"));
        let themes = std::env::var("TJ_RENDER_THEMES").unwrap_or_default();
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        write_logs(&home, 75);
        for theme in std::iter::once("").chain(themes.split(':').filter(|t| !t.is_empty())) {
            let mut cx = HeadlessAppContext::with_platform(
                gpui_kit::platform::current_platform(true).text_system(),
                std::sync::Arc::new(gpui_kit::assets::AllAssets),
                gpui_kit::platform::current_headless_renderer,
            );
            cx.update(|cx| {
                gpui_kit::init(cx);
                crate::fonts::init(cx);
                crate::omarchy::apply(cx, false);
                if !theme.is_empty() {
                    use gpui_kit::component::{Theme, ThemeMode};
                    let state = crate::omarchy::state_dir(&home);
                    std::fs::create_dir_all(&state).unwrap();
                    let _ = std::fs::remove_file(state.join("theme"));
                    std::os::unix::fs::symlink(theme, state.join("theme")).unwrap();
                    let loaded = crate::omarchy::load(&home, None).expect("a theme");
                    Theme::change(if loaded.light { ThemeMode::Light } else { ThemeMode::Dark }, None, cx);
                    Theme::global_mut(cx).apply_config(&std::rc::Rc::new(loaded.config));
                    cx.set_global(loaded.terminal);
                }
                let c = Colors::new(cx);
                let hex = |c: Hsla| format!("#{:06x}", u32::from(Rgba::from(c)) >> 8);
                println!("{theme} {} on {}", c.series.map(hex).join(","), hex(c.bg));
            });
            let name = Path::new(theme).file_name().map_or("default".into(), |n| n.to_string_lossy().into_owned());
            for (shot, width) in [("wide", 1100.), ("narrow", 620.)] {
                let mut view = None;
                let (window, _) = cx
                    .update(|cx| {
                        let bounds = Bounds { origin: Default::default(), size: size(px(width), px(800.)) };
                        let options = WindowOptions {
                            window_bounds: Some(WindowBounds::Windowed(bounds)),
                            focus: false,
                            show: false,
                            ..Default::default()
                        };
                        gpui_kit::open_window(options, cx, |_, cx| {
                            let paths = Paths::in_dir(&home.join("tj"));
                            let made = cx.new(|cx| UsageView::new(paths, home.clone(), false, cx));
                            view = Some(made.clone());
                            made
                        })
                    })
                    .unwrap();
                cx.update_window(window, |_, window, cx| window.render_frame(cx)).unwrap();
                cx.run_until_parked();
                cx.update(|cx| {
                    view.unwrap().update(cx, |v, cx| {
                        if shot == "narrow" {
                            v.query.split = Split::Model;
                            v.query.measure = Measure::Tokens;
                            v.set_range(30, cx);
                        }
                        v.step_day(0, cx);
                        v.step_day(-9, cx);
                        if shot == "wide" {
                            v.step_row(0, cx);
                        }
                    })
                });
                for _ in 0..2 {
                    cx.update_window(window, |_, window, cx| window.render_frame(cx)).unwrap();
                }
                cx.capture_screenshot(window).unwrap().save(out.join(format!("{name}-{shot}.png"))).unwrap();
            }
        }
    }
}
