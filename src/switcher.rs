//! The switcher (Ctrl+Space by default): one list to go anywhere from. It opens on the sessions
//! last used, the one before this first, so opening it and pressing Enter goes back and forth
//! between two. Typing looks through every session, project, ecosystem, branch and worktree, and
//! every command that can run where the keyboard was; `>` first lists the commands alone.
//!
//! Enter opens the row picked. Tab looks inside a project or an ecosystem, and Backspace in an
//! empty box (or Shift+Tab) comes back out. Ctrl+Enter starts a new thread in the row's project,
//! Ctrl+P pins it to the sidebar, and Ctrl with a number opens that session of the sidebar's.
//! Escape and the switcher's own shortcut close it. What's listed is put together in
//! `workspace/places.rs`.

use std::path::PathBuf;
use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::base::{h_flex, v_flex};
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _, WindowExt as _,
    input::{Input, InputEvent, InputState, MoveDown, MoveUp},
};
use gpui_kit::{TestSupportExt as _, prelude::FluentBuilder as _, *};

use crate::keybindings::Command;
use crate::workspace::{OpenSwitcher, Workspace, sidebar::Place, sidebar::SessionState};

/// The shortcut that opens the switcher is bound here too, to close it.
const CONTEXT: &str = "Switcher";

const ROW_HEIGHT: f32 = 34.;
/// The list scrolls past this; only the rows in view are built.
const MAX_LIST_HEIGHT: f32 = 480.;
const AVATAR_SIZE: f32 = 18.;

gpui_kit::actions!(switcher, [LookInside, BackOut, BackOutIfEmpty, TogglePin]);

/// They come before the text box's own keys, and leave it those they have no use for.
pub fn bindings() -> Vec<KeyBinding> {
    let cx = Some("Switcher > Input");
    vec![
        KeyBinding::new("tab", LookInside, cx),
        KeyBinding::new("shift-tab", BackOut, cx),
        KeyBinding::new("backspace", BackOutIfEmpty, cx),
        KeyBinding::new("ctrl-p", TogglePin, cx),
    ]
}

/// What picking a row does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Session(String),
    Checkout(PathBuf),
    /// The project as it was left, in the checkout last used.
    Project(String),
    /// Looks inside.
    Ecosystem(String),
    NewThread(String),
    NewWorktree(String),
    EcosystemPage(String),
    /// A command, by its id in `keybindings::COMMANDS`.
    Command(&'static str),
}

/// What's said at the end of a row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Note {
    Plain(String),
    Session(SessionState),
    Uncommitted,
    Unpushed,
}

#[derive(Clone, Debug)]
pub struct Row {
    pub target: Target,
    pub title: String,
    pub detail: String,
    pub note: Option<Note>,
    /// The project whose picture it has, where Ctrl+Enter starts a thread.
    pub project: Option<String>,
    /// What Tab looks inside, and Ctrl+P pins.
    pub place: Option<Place>,
}

#[derive(Clone, Debug)]
pub enum Line {
    Label(&'static str),
    Row(Row),
}

/// How well a row matches the words typed (lower case), or `None` if one of them isn't in it. The
/// title counts for more than the rest: the whole of it, its start, the starts of its words, then
/// anywhere in it.
pub fn score(words: &[&str], row: &Row) -> Option<u32> {
    let (title, detail) = (row.title.to_lowercase(), row.detail.to_lowercase());
    if !words.iter().all(|w| title.contains(w) || detail.contains(w)) {
        return None;
    }
    let typed = words.join(" ");
    let starts = |w: &&str| title.split(|c: char| !c.is_alphanumeric()).any(|part| part.starts_with(*w));
    Some(if title == typed {
        4
    } else if title.starts_with(&typed) {
        3
    } else if words.iter().all(starts) {
        2
    } else if words.iter().all(|w| title.contains(w)) {
        1
    } else {
        0
    })
}

pub struct SwitcherView {
    workspace: WeakEntity<Workspace>,
    /// What could run where the keyboard was when the switcher opened.
    commands: Vec<&'static Command>,
    filter: Entity<InputState>,
    /// The places looked inside, the innermost last.
    inside: Vec<Place>,
    /// The row picked, not counting labels.
    selected: usize,
    scroll: UniformListScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl SwitcherView {
    pub fn new(
        workspace: WeakEntity<Workspace>,
        inside: Option<Place>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let filter = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Go to a session, project or branch, or run a command (>)")
        });
        // Before the filter takes the keyboard. The switcher's own shortcut is left out.
        let commands = crate::keybindings::COMMANDS
            .iter()
            .filter(|c| c.id != "find" && window.is_action_available(&*c.action(), cx))
            .collect();
        let subscriptions =
            vec![cx.subscribe_in(&filter, window, |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => this.pick_first(cx),
                InputEvent::PressEnter { secondary: true, .. } => this.new_thread(window, cx),
                InputEvent::PressEnter { .. } => {
                    if let Some(row) = this.picked(cx) {
                        this.open(&row, window, cx);
                    }
                }
                _ => {}
            })];
        Self {
            workspace,
            commands,
            filter,
            inside: inside.into_iter().collect(),
            selected: 0,
            scroll: UniformListScrollHandle::new(),
            _subscriptions: subscriptions,
        }
    }

    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.filter.update(cx, |i, cx| i.focus(window, cx));
    }

    fn lines(&self, cx: &App) -> Vec<Line> {
        let Some(workspace) = self.workspace.upgrade() else { return Vec::new() };
        let query = self.filter.read(cx).value().to_lowercase();
        let commands = || self.commands.iter().map(|c| command_row(c, cx));
        if let Some(query) = query.trim_start().strip_prefix('>') {
            let words: Vec<&str> = query.split_whitespace().collect();
            let mut found: Vec<(u32, Row)> = commands().filter_map(|row| Some((score(&words, &row)?, row))).collect();
            // Stable, so equals keep the Keybindings tab's order.
            found.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
            return found.into_iter().map(|(_, row)| Line::Row(row)).collect();
        }
        let words: Vec<&str> = query.split_whitespace().collect();
        let commands = if self.inside.is_empty() { commands().collect() } else { Vec::new() };
        workspace.read(cx).switcher_lines(self.inside.last(), &words, commands, cx)
    }

    fn picked(&self, cx: &App) -> Option<Row> {
        let rows = self.lines(cx).into_iter().filter_map(|line| match line {
            Line::Row(row) => Some(row),
            Line::Label(_) => None,
        });
        rows.take(self.selected + 1).last()
    }

    fn pick_first(&mut self, cx: &mut Context<Self>) {
        self.selected = 0;
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        cx.notify();
    }

    fn move_selection(&mut self, step: isize, cx: &mut Context<Self>) {
        // Where each row is among the lines.
        let lines = self.lines(cx);
        let rows: Vec<usize> = (0..lines.len()).filter(|ix| matches!(lines[*ix], Line::Row(_))).collect();
        if rows.is_empty() {
            return;
        }
        self.selected = (self.selected.min(rows.len() - 1) as isize + step).rem_euclid(rows.len() as isize) as usize;
        // The first row brings its label along.
        let line = if self.selected == 0 { 0 } else { rows[self.selected] };
        self.scroll.scroll_to_item(line, ScrollStrategy::Nearest);
        cx.notify();
    }

    /// Look inside `place`, or with `None` come back out of the one shown. False if there's none.
    fn look(&mut self, place: Option<Place>, window: &mut Window, cx: &mut Context<Self>) -> bool {
        match place {
            Some(place) => self.inside.push(place),
            None if self.inside.pop().is_none() => return false,
            None => {}
        }
        self.filter.update(cx, |i, cx| i.set_value("", window, cx));
        self.pick_first(cx);
        true
    }

    fn open(&mut self, row: &Row, window: &mut Window, cx: &mut Context<Self>) {
        if let Target::Ecosystem(id) = &row.target {
            self.look(Some(Place::Ecosystem(id.clone())), window, cx);
            return;
        }
        window.close_dialog(cx);
        if let Target::Command(id) = row.target {
            // Once the keyboard is back where it was, as if its keys were pressed there.
            if let Some(command) = crate::keybindings::command(id) {
                window.defer(cx, move |window, cx| window.dispatch_action(command.action(), cx));
            }
            return;
        }
        let _ = self.workspace.update(cx, |w, cx| match &row.target {
            Target::Session(id) => w.open_thread(id, window, cx),
            Target::Checkout(path) => w.open_checkout(path, window, cx),
            Target::Project(id) => w.open_last_used(id, window, cx),
            Target::NewThread(id) => w.new_thread(id, window, cx),
            Target::NewWorktree(id) => w.open_worktree_dialog(id, window, cx),
            Target::EcosystemPage(id) | Target::Ecosystem(id) => w.open_ecosystem(id, window, cx),
            Target::Command(_) => {}
        });
    }

    fn new_thread(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.picked(cx) else { return };
        match (&row.target, &row.project) {
            (_, None) => {}
            // In the worktree itself, not its main checkout.
            (Target::Session(_) | Target::Checkout(_), Some(project)) => {
                window.close_dialog(cx);
                let _ = self.workspace.update(cx, |w, cx| w.new_thread_beside(&row.target, project, window, cx));
            }
            (_, Some(project)) => {
                self.open(&Row { target: Target::NewThread(project.clone()), ..row.clone() }, window, cx)
            }
        }
    }

    /// Ctrl+1 to Ctrl+9 open that session of the sidebar's.
    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = &event.keystroke;
        if key.modifiers != Modifiers::control() {
            return;
        }
        let Some(number) = key.key.parse::<usize>().ok().filter(|n| (1..=9).contains(n)) else { return };
        cx.stop_propagation();
        window.prevent_default();
        window.close_dialog(cx);
        let _ = self.workspace.update(cx, |w, cx| w.open_numbered(number, window, cx));
    }

    /// The names of the places looked inside.
    fn path(&self, cx: &App) -> Vec<String> {
        let Some(workspace) = self.workspace.upgrade() else { return Vec::new() };
        let workspace = workspace.read(cx);
        self.inside.iter().filter_map(|place| workspace.place_name(place, cx)).collect()
    }
}

/// A command's row, with its key at the end.
fn command_row(command: &Command, cx: &App) -> Row {
    Row {
        target: Target::Command(command.id),
        title: command.label.into(),
        detail: String::new(),
        note: crate::keybindings::label(command.id, cx).map(Note::Plain),
        project: None,
        place: None,
    }
}

fn row_id(target: &Target) -> SharedString {
    SharedString::from(match target {
        Target::Session(id) => format!("switcher-session-{id}"),
        Target::Checkout(path) => format!("switcher-checkout-{}", path.display()),
        Target::Project(id) => format!("switcher-{id}"),
        Target::Ecosystem(id) => format!("switcher-ecosystem-{id}"),
        Target::NewThread(_) => "switcher-new-thread".into(),
        Target::NewWorktree(_) => "switcher-new-worktree".into(),
        Target::EcosystemPage(_) => "switcher-ecosystem-page".into(),
        Target::Command(id) => format!("switcher-command-{id}"),
    })
}

/// The row's picture: its project's, or a sign of what it does.
fn mark(row: &Row, workspace: &Workspace, cx: &App) -> AnyElement {
    let icon = match &row.target {
        Target::Session(_) | Target::Project(_) => {
            if let Some(project) = row.project.as_ref().and_then(|id| workspace.project_by_id(id)) {
                return workspace.project_avatar(project, AVATAR_SIZE, cx);
            }
            IconName::Folder
        }
        Target::Checkout(_) => IconName::GitBranch,
        Target::Ecosystem(_) | Target::EcosystemPage(_) => IconName::Workflow,
        Target::NewThread(_) => IconName::Plus,
        Target::NewWorktree(_) => IconName::GitFork,
        Target::Command(_) => IconName::ChevronRight,
    };
    let icon = Icon::new(icon).small();
    div().flex_none().size(px(AVATAR_SIZE)).flex().items_center().justify_center().child(icon).into_any_element()
}

impl Render for SwitcherView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut count = 0;
        // Each line with its place among the rows.
        let lines: Vec<(usize, Line)> = self
            .lines(cx)
            .into_iter()
            .map(|line| {
                let ix = count;
                count += usize::from(matches!(line, Line::Row(_)));
                (ix, line)
            })
            .collect();
        self.selected = self.selected.min(count.saturating_sub(1));
        let selected = self.selected;
        let lines = Rc::new(lines);
        let theme = cx.theme();
        let (fg, muted, hover, picked) =
            (theme.foreground, theme.foreground.opacity(0.6), theme.accent.opacity(0.5), theme.accent);
        let (dirty, unpushed) = (theme.danger, theme.warning);
        let height = (lines.len() as f32 * ROW_HEIGHT).min(MAX_LIST_HEIGHT);
        let (workspace, view) = (self.workspace.clone(), cx.entity().downgrade());
        let path = self.path(cx);

        let list = {
            let lines = lines.clone();
            uniform_list("switcher-list", lines.len(), move |range, _, cx| {
                let Some(workspace) = workspace.upgrade() else { return Vec::new() };
                range
                    .map(|line| {
                        let (ix, line) = &lines[line];
                        let row = match line {
                            Line::Label(text) => {
                                return h_flex()
                                    .w_full()
                                    .h(px(ROW_HEIGHT))
                                    .px_2()
                                    .pb_1()
                                    .items_end()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(muted)
                                    .child(text.to_uppercase())
                                    .into_any_element();
                            }
                            Line::Row(row) => row,
                        };
                        let w = workspace.read(cx);
                        let pinned = row.place.as_ref().is_some_and(|place| w.is_pinned(place));
                        let (view, clicked) = (view.clone(), row.clone());
                        let note = row.note.as_ref().map(|note| match note {
                            Note::Plain(text) => (text.clone(), muted),
                            Note::Session(state) => (state.word().to_string(), state.color(cx)),
                            Note::Uncommitted => ("uncommitted".into(), dirty),
                            Note::Unpushed => ("unpushed".into(), unpushed),
                        });
                        h_flex()
                            .id(row_id(&row.target))
                            .test_support()
                            .w_full()
                            .h(px(ROW_HEIGHT))
                            .px_2()
                            .gap_2()
                            .rounded_md()
                            .cursor_pointer()
                            .when(*ix == selected, |el| el.bg(picked))
                            .hover(|el| el.bg(hover))
                            .child(mark(row, w, cx))
                            .child(
                                div()
                                    .flex_none()
                                    .max_w(px(330.))
                                    .truncate()
                                    .text_sm()
                                    .text_color(fg)
                                    .child(row.title.clone()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(row.detail.clone()),
                            )
                            .when(pinned, |el| el.child(Icon::new(IconName::Pin).xsmall().text_color(muted)))
                            .children(
                                note.map(|(text, color)| div().flex_none().text_xs().text_color(color).child(text)),
                            )
                            .on_click(move |_, window, cx| {
                                let _ = view.update(cx, |v, cx| v.open(&clicked, window, cx));
                            })
                            .into_any_element()
                    })
                    .collect()
            })
            .track_scroll(&self.scroll)
            .w_full()
            .h(px(height))
        };

        let hint = if self.inside.is_empty() {
            "Enter opens · Tab looks inside a project · Ctrl+Enter new thread there · Ctrl+P pins · > lists commands"
        } else {
            "Enter opens · Backspace goes back · Ctrl+Enter new thread there · Ctrl+P pins to the sidebar"
        };
        v_flex()
            .key_context(CONTEXT)
            .gap_2()
            .on_action(|_: &OpenSwitcher, window, cx| window.close_dialog(cx))
            .on_action(cx.listener(|this, _: &LookInside, window, cx| {
                if let Some(place) = this.picked(cx).and_then(|row| row.place) {
                    this.look(Some(place), window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &BackOut, window, cx| {
                this.look(None, window, cx);
            }))
            .on_action(cx.listener(|this, _: &BackOutIfEmpty, window, cx| {
                if !this.filter.read(cx).value().is_empty() || !this.look(None, window, cx) {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &TogglePin, _, cx| {
                // Inside a place, the rows that aren't places stand for it.
                if let Some(place) = this.picked(cx).and_then(|row| row.place).or_else(|| this.inside.last().cloned()) {
                    let _ = this.workspace.update(cx, |w, cx| w.toggle_pin(&place, cx));
                    cx.notify();
                }
            }))
            .capture_key_down(cx.listener(Self::key_down))
            // The filter keeps the keyboard; Up and Down move through the list instead of its text.
            .capture_action(cx.listener(|this, _: &MoveUp, _, cx| {
                this.move_selection(-1, cx);
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|this, _: &MoveDown, _, cx| {
                this.move_selection(1, cx);
                cx.stop_propagation();
            }))
            .when(!path.is_empty(), |el| {
                el.child(
                    div()
                        .id("switcher-inside")
                        .test_support()
                        .px_2()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(path.join("  ›  ")),
                )
            })
            .child(Input::new(&self.filter).cleanable(true))
            .map(|el| {
                if count == 0 {
                    el.child(div().py_4().text_sm().text_color(muted).text_center().child("Nothing matches."))
                } else {
                    el.child(list)
                }
            })
            .child(div().px_2().text_xs().text_color(muted).child(hint))
    }
}

#[cfg(test)]
mod tests {
    use super::{Row, Target, score};

    fn row(title: &str, detail: &str) -> Row {
        let target = Target::Session(title.into());
        Row { target, title: title.into(), detail: detail.into(), note: None, project: None, place: None }
    }

    #[test]
    fn the_closer_the_title_the_higher_the_row() {
        let at = |typed: &str, title: &str, detail: &str| {
            score(&typed.split_whitespace().collect::<Vec<_>>(), &row(title, detail))
        };
        assert_eq!(at("vord", "Vord", "~/src/vord"), Some(4), "all of it");
        assert_eq!(at("vo", "Vord", "~/src/vord"), Some(3), "its start");
        assert_eq!(at("fix par", "The parser fix", ""), Some(2), "words by their starts, in any order");
        assert_eq!(at("arse", "The parser fix", ""), Some(1), "somewhere in it");
        assert_eq!(at("vord fix", "The parser fix", "Vord · main"), Some(0), "with the rest of the row");
        assert_eq!(at("rustle", "The parser fix", "Vord · main"), None);
        assert_eq!(at("", "The parser fix", ""), Some(3), "no words: everything");
    }
}
