//! The switcher (Ctrl+Space by default): the sessions in use as a row of buttons, then every project
//! and its checkouts (the main branch and linked worktrees), as the sidebar lists them, in one
//! filtered list. Picking a session shows it; picking a project opens a new thread's start screen
//! in it; picking a checkout opens it as its sidebar row does.
//!
//! The filter keeps the keyboard: Up/Down move through the sessions' row and the list, Left/Right
//! along the row, Enter opens what's picked. Holding Ctrl numbers the sessions, and Ctrl with the
//! number opens one. Escape, Ctrl+Enter and the switcher's own shortcut close it. A session matches
//! on its branch, title or project; a checkout on its branch, its folder or its project's name, so
//! typing a project's name lists the project and its checkouts.

use std::path::PathBuf;
use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::base::{h_flex, v_flex};
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _, WindowExt as _,
    input::{Input, InputEvent, InputState, MoveDown, MoveLeft, MoveRight, MoveUp},
    tooltip::Tooltip,
};
use gpui_kit::{TestSupportExt as _, prelude::FluentBuilder as _, *};

use crate::attention::AttentionKind;
use crate::changes::CheckoutStatus;
use crate::thread::Status;
use crate::workspace::{OpenSwitcher, Workspace};

/// The shortcut that opens the switcher is bound here too, to close it.
const CONTEXT: &str = "Switcher";

const ROW_HEIGHT: f32 = 34.;
/// The list scrolls past this; only the rows in view are built.
const MAX_LIST_HEIGHT: f32 = 420.;
const AVATAR_SIZE: f32 = 18.;
/// Three sessions to a line.
const SESSION_WIDTH: f32 = 188.;
/// Ctrl+1 to Ctrl+9.
const NUMBERED: usize = 9;

/// A session in use: a button above the list.
#[derive(Clone, Debug)]
pub struct Session {
    pub thread_id: String,
    pub project_id: String,
    pub project_name: String,
    /// Its checkout, as the sidebar labels it.
    pub label: String,
    pub title: String,
    pub status: Status,
    /// What it did that hasn't been looked at.
    pub unseen: Option<AttentionKind>,
    /// The session on show.
    pub current: bool,
}

impl Session {
    fn matches(&self, words: &[&str]) -> bool {
        let haystack = format!("{} {} {}", self.label, self.title, self.project_name).to_lowercase();
        words.iter().all(|w| haystack.contains(w))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    Project,
    Checkout,
}

/// One row: a project, or one of its checkouts.
#[derive(Clone, Debug)]
pub struct Entry {
    pub kind: EntryKind,
    /// The project's id for a project, the checkout's folder for a checkout.
    pub id: String,
    /// The project the group's header stands for.
    pub project_id: String,
    /// The project's name, or the checkout's label as the sidebar shows it.
    pub title: String,
    /// The folder, shortened to `~`.
    pub detail: String,
    pub project_name: String,
    /// A checkout's folder, opened when it's picked.
    pub path: Option<PathBuf>,
    pub icon: IconName,
    pub status: CheckoutStatus,
    /// The checkout on show.
    pub current: bool,
}

impl Entry {
    /// Whether every word of the (lower-case) query is in the row's title, folder or project name.
    pub fn matches(&self, words: &[&str]) -> bool {
        let haystack = match self.kind {
            EntryKind::Project => self.title.to_lowercase(),
            EntryKind::Checkout => format!("{} {} {}", self.title, self.detail, self.project_name).to_lowercase(),
        };
        words.iter().all(|w| haystack.contains(w))
    }
}

pub struct SwitcherView {
    workspace: WeakEntity<Workspace>,
    filter: Entity<InputState>,
    /// The row picked, in the filtered list.
    selected: usize,
    /// The session picked, among those that match.
    session: usize,
    /// Whether the pick is in the sessions' row rather than the list.
    in_sessions: bool,
    /// Ctrl is held: the sessions show their numbers.
    numbered: bool,
    scroll: UniformListScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl SwitcherView {
    /// `session` is the one to start on; without it the list's first row is picked.
    pub fn new(
        workspace: WeakEntity<Workspace>,
        session: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let filter =
            cx.new(|cx| InputState::new(window, cx).placeholder("Find a session, project, branch or worktree"));
        let subscriptions =
            vec![cx.subscribe_in(&filter, window, |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    (this.selected, this.session, this.in_sessions) = (0, 0, false);
                    this.scroll.scroll_to_item(0, ScrollStrategy::Top);
                    cx.notify();
                }
                InputEvent::PressEnter { secondary: true, .. } => window.close_dialog(cx),
                InputEvent::PressEnter { .. } => this.open_selected(window, cx),
                _ => {}
            })];
        Self {
            workspace,
            filter,
            selected: 0,
            session: session.unwrap_or(0),
            in_sessions: session.is_some(),
            // Still held from the shortcut that opened it, usually.
            numbered: window.modifiers().control,
            scroll: UniformListScrollHandle::new(),
            _subscriptions: subscriptions,
        }
    }

    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.filter.update(cx, |i, cx| i.focus(window, cx));
    }

    /// The sessions and the list's rows that match the filter.
    fn found(&self, cx: &App) -> (Vec<Session>, Vec<Entry>) {
        let Some(workspace) = self.workspace.upgrade() else { return Default::default() };
        let query = self.filter.read(cx).value().to_lowercase();
        let words: Vec<&str> = query.split_whitespace().collect();
        let workspace = workspace.read(cx);
        (
            workspace.active_sessions(cx).into_iter().filter(|s| s.matches(&words)).collect(),
            workspace.switcher_entries().into_iter().filter(|e| e.matches(&words)).collect(),
        )
    }

    /// The session picked, if the pick is in the sessions' row: with no rows to pick, it is.
    fn picked_session(&self, sessions: usize, entries: usize) -> Option<usize> {
        (sessions > 0 && (self.in_sessions || entries == 0)).then(|| self.session.min(sessions - 1))
    }

    /// Up and Down go round the list, with the sessions' row as one more line above it.
    fn move_selection(&mut self, step: isize, cx: &mut Context<Self>) {
        let (sessions, entries) = self.found(cx);
        let above = usize::from(!sessions.is_empty());
        let count = entries.len() + above;
        if count == 0 {
            return;
        }
        let at = match self.picked_session(sessions.len(), entries.len()) {
            Some(_) => 0,
            None => self.selected.min(entries.len().saturating_sub(1)) + above,
        };
        let next = (at as isize + step).rem_euclid(count as isize) as usize;
        self.in_sessions = next < above;
        if !self.in_sessions {
            self.selected = next - above;
            self.scroll.scroll_to_item(self.selected, ScrollStrategy::Nearest);
        }
        cx.notify();
    }

    /// Left and Right move along the sessions. False when the pick is in the list, where they
    /// move the filter's caret.
    fn move_session(&mut self, step: isize, cx: &mut Context<Self>) -> bool {
        let (sessions, entries) = self.found(cx);
        let Some(at) = self.picked_session(sessions.len(), entries.len()) else { return false };
        self.session = (at as isize + step).rem_euclid(sessions.len() as isize) as usize;
        cx.notify();
        true
    }

    fn open_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (sessions, entries) = self.found(cx);
        if let Some(ix) = self.picked_session(sessions.len(), entries.len()) {
            open_session(&self.workspace, &sessions[ix].thread_id, window, cx);
        } else if let Some(entry) = entries.get(self.selected.min(entries.len().saturating_sub(1))) {
            open(&self.workspace, entry, window, cx);
        }
    }

    /// Ctrl+1 to Ctrl+9 open the session with that number.
    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = &event.keystroke;
        if key.modifiers != Modifiers::control() {
            return;
        }
        let Some(number) = key.key.parse::<usize>().ok().filter(|n| (1..=NUMBERED).contains(n)) else { return };
        cx.stop_propagation();
        window.prevent_default();
        if let Some(session) = self.found(cx).0.get(number - 1) {
            open_session(&self.workspace, &session.thread_id, window, cx);
        }
    }

    fn render_sessions(&self, sessions: &[Session], picked: Option<usize>, cx: &mut Context<Self>) -> Option<Div> {
        if sessions.is_empty() {
            return None;
        }
        let workspace = self.workspace.upgrade()?;
        let theme = cx.theme();
        let (fg, muted) = (theme.foreground, theme.foreground.opacity(0.6));
        let buttons = sessions.iter().enumerate().map(|(ix, session)| {
            let on = picked == Some(ix);
            // The sidebar's colours for the same states.
            let dot = match (session.unseen, session.status) {
                (Some(AttentionKind::Finished), _) => Some((theme.success, "finished")),
                (Some(AttentionKind::Stopped), _) => Some((theme.danger, "stopped on a problem")),
                (Some(_), _) | (None, Status::AwaitingApproval) => Some((theme.warning, "waiting for you")),
                (None, Status::Running) => Some((theme.primary, "working")),
                (None, Status::Idle) => None,
            };
            let state = match (session.current, dot) {
                (true, _) => " · current".into(),
                (false, Some((_, state))) => format!(" · {state}"),
                (false, None) => String::new(),
            };
            let tip = format!("{} · {}{state}\n{}", session.project_name, session.label, session.title);
            // The number takes the picture's place, so nothing moves as Ctrl goes down and up.
            let mark = if self.numbered && ix < NUMBERED {
                div()
                    .id(SharedString::from(format!("switcher-number-{}", ix + 1)))
                    .test_support()
                    .flex_none()
                    .size(px(AVATAR_SIZE))
                    .rounded_sm()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(theme.primary)
                    .text_color(theme.primary_foreground)
                    .text_xs()
                    .font_weight(FontWeight::BOLD)
                    .child((ix + 1).to_string())
                    .into_any_element()
            } else {
                let w = workspace.read(cx);
                match w.project_by_id(&session.project_id) {
                    Some(project) => w.project_avatar(project, AVATAR_SIZE, cx),
                    None => div().size(px(AVATAR_SIZE)).into_any_element(),
                }
            };
            let line = || div().w_full().overflow_hidden().whitespace_nowrap().text_ellipsis();
            let (workspace, id) = (self.workspace.clone(), session.thread_id.clone());
            h_flex()
                .id(SharedString::from(format!("switcher-session-{}", session.thread_id)))
                .test_support()
                .w(px(SESSION_WIDTH))
                .px_2()
                .py_1()
                .gap_2()
                .rounded_md()
                .border_1()
                .border_color(if on { theme.primary } else { theme.border })
                .cursor_pointer()
                .when(on, |el| el.bg(theme.accent))
                .hover(|el| el.bg(theme.accent.opacity(0.5)))
                .child(mark)
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(line().text_sm().text_color(fg).child(session.label.clone()))
                        .child(line().text_xs().text_color(muted).child(session.title.clone())),
                )
                .children(dot.map(|(color, _)| div().flex_none().size_1p5().rounded_full().bg(color)))
                .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                .on_click(move |_, window, cx| open_session(&workspace, &id, window, cx))
        });
        Some(h_flex().flex_wrap().gap_2().children(buttons))
    }
}

/// Close the switcher and show the session.
fn open_session(workspace: &WeakEntity<Workspace>, thread_id: &str, window: &mut Window, cx: &mut App) {
    window.close_dialog(cx);
    let _ = workspace.update(cx, |w, cx| w.open_thread(thread_id, window, cx));
}

/// Close the switcher and open the row: a project's start screen, or the checkout.
fn open(workspace: &WeakEntity<Workspace>, entry: &Entry, window: &mut Window, cx: &mut App) {
    window.close_dialog(cx);
    let _ = workspace.update(cx, |w, cx| match (&entry.kind, &entry.path) {
        (EntryKind::Checkout, Some(path)) => w.open_checkout(path, window, cx),
        _ => w.new_thread(&entry.project_id, window, cx),
    });
}

impl Render for SwitcherView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (sessions, entries) = self.found(cx);
        let session = self.picked_session(sessions.len(), entries.len());
        let row = self.render_sessions(&sessions, session, cx);
        let entries = Rc::new(entries);
        self.selected = self.selected.min(entries.len().saturating_sub(1));
        // One pick at a time: none in the list while it's in the sessions' row.
        let selected = session.is_none().then_some(self.selected);
        let theme = cx.theme();
        let (fg, muted, hover, picked) =
            (theme.foreground, theme.foreground.opacity(0.6), theme.accent.opacity(0.5), theme.accent);
        let (dirty, unpushed) = (theme.danger, theme.warning);
        let height = (entries.len() as f32 * ROW_HEIGHT).min(MAX_LIST_HEIGHT);
        let workspace = self.workspace.clone();

        let list = {
            let entries = entries.clone();
            uniform_list("switcher-list", entries.len(), move |range, _, cx| {
                let ws = workspace.upgrade();
                range
                    .map(|ix| {
                        let entry = &entries[ix];
                        let (workspace, clicked) = (workspace.clone(), entry.clone());
                        let id = match entry.kind {
                            EntryKind::Project => format!("switcher-{}", entry.id),
                            EntryKind::Checkout => format!("switcher-checkout-{}", entry.id),
                        };
                        let row = h_flex()
                            .id(SharedString::from(id))
                            .test_support()
                            .w_full()
                            .h(px(ROW_HEIGHT))
                            .px_2()
                            .gap_2()
                            .rounded_md()
                            .cursor_pointer()
                            .when(Some(ix) == selected, |el| el.bg(picked))
                            .hover(|el| el.bg(hover))
                            .on_click(move |_, window, cx| open(&workspace, &clicked, window, cx));
                        let title = |text: String, weight: FontWeight, color: Hsla| {
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_sm()
                                .font_weight(weight)
                                .text_color(color)
                                .child(text)
                        };
                        let detail = |text: String| {
                            div()
                                .flex_none()
                                .max_w(px(220.))
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_xs()
                                .text_color(muted)
                                .child(text)
                        };
                        match entry.kind {
                            EntryKind::Project => {
                                let avatar = ws.as_ref().and_then(|w| {
                                    let w = w.read(cx);
                                    w.project_by_id(&entry.project_id).map(|p| w.project_avatar(p, AVATAR_SIZE, cx))
                                });
                                row.children(avatar)
                                    .child(title(entry.title.clone(), FontWeight::SEMIBOLD, fg))
                                    .child(detail(entry.detail.clone()))
                                    .child(div().flex_none().text_xs().text_color(muted).child("New thread"))
                            }
                            EntryKind::Checkout => {
                                // Coloured as the sidebar colours it: red with edits, amber with
                                // commits not pushed; the one on show is plain.
                                let status = if entry.current { CheckoutStatus::Clean } else { entry.status };
                                let icon = Icon::new(entry.icon).xsmall().map(|icon| match status {
                                    CheckoutStatus::Clean => icon,
                                    CheckoutStatus::Dirty => icon.text_color(dirty),
                                    CheckoutStatus::Unpushed => icon.text_color(unpushed),
                                });
                                row.pl(px(8. + AVATAR_SIZE))
                                    .child(icon)
                                    .child(title(entry.title.clone(), FontWeight::NORMAL, fg))
                                    .child(detail(if entry.current {
                                        format!("{} · current", entry.detail)
                                    } else {
                                        entry.detail.clone()
                                    }))
                            }
                        }
                    })
                    .collect()
            })
            .track_scroll(&self.scroll)
            .w_full()
            .h(px(height))
        };

        v_flex()
            .key_context(CONTEXT)
            .gap_3()
            .on_action(|_: &OpenSwitcher, window, cx| window.close_dialog(cx))
            .on_modifiers_changed(cx.listener(|this, event: &ModifiersChangedEvent, _, cx| {
                if this.numbered != event.modifiers.control {
                    this.numbered = event.modifiers.control;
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
            .capture_action(cx.listener(|this, _: &MoveLeft, _, cx| {
                if this.move_session(-1, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &MoveRight, _, cx| {
                if this.move_session(1, cx) {
                    cx.stop_propagation();
                }
            }))
            .children(row)
            .child(Input::new(&self.filter).cleanable(true))
            .map(|el| {
                if entries.is_empty() {
                    el.child(
                        div().py_4().text_sm().text_color(muted).text_center().child("No projects or checkouts match."),
                    )
                } else {
                    el.child(list)
                }
            })
            .child(div().text_xs().text_color(muted).child(
                "↑↓←→ move · Enter opens · hold Ctrl for session numbers · a project starts a new thread · Esc closes",
            ))
    }
}

#[cfg(test)]
mod tests {
    use super::{Entry, EntryKind};

    fn entry(kind: EntryKind, title: &str, detail: &str, project: &str) -> Entry {
        Entry {
            kind,
            id: title.into(),
            project_id: project.into(),
            title: title.into(),
            detail: detail.into(),
            project_name: project.into(),
            path: None,
            icon: gpui_kit::assets::IconName::GitBranch,
            status: crate::changes::CheckoutStatus::Clean,
            current: false,
        }
    }

    #[test]
    fn a_checkout_matches_on_its_branch_folder_or_project() {
        let tree = entry(EntryKind::Checkout, "fix/parser · vord-parser", "~/src/vord-parser", "Vord");
        assert!(tree.matches(&["parser"]));
        assert!(tree.matches(&["vord", "fix"]), "words can come from both");
        assert!(tree.matches(&["~/src"]), "the folder counts");
        assert!(!tree.matches(&["rustle"]));
        let project = entry(EntryKind::Project, "Vord", "~/src/vord", "Vord");
        assert!(project.matches(&["vo"]) && !project.matches(&["parser"]));
        assert!(project.matches(&[]), "no words: everything");
    }
}
