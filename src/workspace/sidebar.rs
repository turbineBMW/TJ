//! The sidebar: the sessions the user has open, the latest activity first, and the projects and
//! ecosystems pinned under them. Everything else is reached through the switcher (`switcher.rs`).
//!
//! A session goes to the top when it's messaged, or its agent asks something, finishes or stops.
//! Looking at one moves nothing, nor does each step of a turn, so sessions at work side by side
//! don't keep trading places.
//!
//! A session joins the list when it's opened, messaged or wants the user, and stays until it's
//! closed. A new thread left without a word goes by itself. Both lists are this machine's own.

use std::path::Path;

use gpui_kit::{
    assets::IconName,
    base::{h_flex, v_flex},
    component::{
        ActiveTheme as _, Icon, Sizable as _, WindowExt as _,
        button::{Button, ButtonVariants as _},
        input::Input,
        menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem},
        tooltip::Tooltip,
    },
    prelude::FluentBuilder as _,
    *,
};

use super::{Checkout, RenameTarget, Workspace};
use crate::agent::AgentKind;
use crate::attention::AttentionKind;
use crate::clawd::Pose;
use crate::store::{Project, ThreadMeta};
use crate::thread::Status;

/// How many projects and ecosystems are pinned to begin with.
const PINNED_AT_FIRST: usize = 8;
/// To begin with, the sessions used this recently (in seconds) are open, up to so many.
const OPEN_AT_FIRST: (u64, usize) = (2 * 24 * 60 * 60, 6);
const AVATAR_SIZE: f32 = 18.;
/// What tells an ecosystem's pin from a project's.
const ECOSYSTEM: &str = "ecosystem:";

/// Somewhere to look for sessions: a project with its worktrees, or an ecosystem.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Place {
    /// By the id of its main checkout's project.
    Project(String),
    Ecosystem(String),
}

impl Place {
    /// How it's saved among the pins.
    fn pin(&self) -> String {
        match self {
            Place::Project(id) => id.clone(),
            Place::Ecosystem(id) => format!("{ECOSYSTEM}{id}"),
        }
    }

    fn from_pin(pin: &str) -> Self {
        match pin.strip_prefix(ECOSYSTEM) {
            Some(id) => Place::Ecosystem(id.into()),
            None => Place::Project(pin.into()),
        }
    }
}

/// What a session is up to, as the sidebar and the switcher say it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionState {
    Working,
    NeedsYou,
    Finished,
    Stopped,
}

impl SessionState {
    pub fn word(self) -> &'static str {
        match self {
            SessionState::Working => "working",
            SessionState::NeedsYou => "needs you",
            SessionState::Finished => "finished",
            SessionState::Stopped => "stopped",
        }
    }

    pub fn color(self, cx: &App) -> Hsla {
        let theme = cx.theme();
        match self {
            SessionState::Working => theme.primary,
            SessionState::NeedsYou => theme.warning,
            SessionState::Finished => theme.success,
            SessionState::Stopped => theme.danger,
        }
    }
}

impl Workspace {
    // ---------- what's open ----------

    /// The sessions in the sidebar, in its order.
    pub(crate) fn open_sessions(&self) -> Vec<(&Project, &ThreadMeta)> {
        let open = self.state.open_threads.iter().flatten();
        open.filter_map(|id| self.state.thread(id)).filter(|(_, t)| !t.archived).collect()
    }

    /// `None` for one that's idle and has nothing new to show.
    pub(crate) fn session_state(&self, thread: &ThreadMeta, cx: &App) -> Option<SessionState> {
        let status = self.threads.get(&thread.id).map_or(Status::Idle, |t| t.read(cx).status);
        match (thread.unseen.as_ref().map(|a| a.kind), status) {
            (Some(AttentionKind::Finished), _) => Some(SessionState::Finished),
            (Some(AttentionKind::Stopped), _) => Some(SessionState::Stopped),
            (Some(_), _) | (None, Status::AwaitingApproval) => Some(SessionState::NeedsYou),
            (None, Status::Running) => Some(SessionState::Working),
            (None, Status::Idle) => None,
        }
    }

    /// How Clawd shows what a Claude session is up to.
    pub(crate) fn clawd_pose(&self, thread: &ThreadMeta, cx: &App) -> Pose {
        match self.session_state(thread, cx) {
            Some(SessionState::Working) => Pose::Working,
            Some(SessionState::NeedsYou) => Pose::Asking,
            Some(SessionState::Finished) => Pose::Done,
            Some(SessionState::Stopped) => Pose::Stopped,
            None if self.threads.get(&thread.id).is_some_and(|t| t.read(cx).runs_in_background()) => Pose::Background,
            None => Pose::Idle,
        }
    }

    /// Whether nothing was said in the thread yet, nor typed in its prompt box.
    pub(super) fn is_blank(&self, thread: &ThreadMeta, cx: &App) -> bool {
        thread.title.is_none()
            && thread.session_id.is_none()
            && self.threads.get(&thread.id).is_none_or(|view| {
                let view = view.read(cx);
                view.is_fresh() && view.status == Status::Idle && view.prompt_text(cx).trim().is_empty()
            })
    }

    /// List a session, at the top, unless it already is.
    pub(super) fn keep_open(&mut self, thread_id: &str) {
        let open = self.state.open_threads.get_or_insert_default();
        if !open.iter().any(|id| id == thread_id) {
            open.insert(0, thread_id.to_string());
        }
    }

    /// Something happened in a session: it goes to the top of the list, joining it if need be.
    pub(super) fn bump(&mut self, thread_id: &str) {
        let open = self.state.open_threads.get_or_insert_default();
        open.retain(|id| id != thread_id);
        open.insert(0, thread_id.to_string());
        if self.active.as_deref() == Some(thread_id) {
            // The row on show stays in view, past the label.
            self.sidebar_scroll.scroll_to_item(1);
        }
    }

    /// The thread on show changed to `thread_id`: list it, and drop a new thread left blank.
    pub(super) fn moved_to(&mut self, before: Option<String>, thread_id: &str, cx: &App) {
        let blank = before
            .filter(|id| id != thread_id)
            .filter(|id| self.state.thread(id).is_none_or(|(_, t)| self.is_blank(t, cx)));
        if let (Some(blank), Some(open)) = (blank, &mut self.state.open_threads) {
            open.retain(|id| *id != blank);
        }
        self.keep_open(thread_id);
        self.visited_threads.retain(|id| id != thread_id);
        self.visited_threads.push(thread_id.to_string());
        if let Some(ix) = self.open_sessions().iter().position(|(_, t)| t.id == thread_id) {
            self.sidebar_scroll.scroll_to_item(ix + 1);
        }
    }

    /// The first time this version runs: open the latest sessions, and pin what the sidebar led
    /// with.
    pub(super) fn first_lists(&mut self, cx: &App) {
        if self.state.open_threads.is_none() {
            let (recent, count) = OPEN_AT_FIRST;
            let since = crate::store::now().saturating_sub(recent);
            let mut latest: Vec<&ThreadMeta> = self
                .state
                .projects
                .iter()
                .flat_map(|p| &p.threads)
                .filter(|t| !t.archived && (t.unseen.is_some() || t.updated_at >= since && !self.is_blank(t, cx)))
                .collect();
            latest.sort_by_key(|t| std::cmp::Reverse((t.unseen.is_some(), t.updated_at)));
            self.state.open_threads = Some(latest.into_iter().take(count).map(|t| t.id.clone()).collect());
        }
        if self.state.pinned.is_none() {
            let mut pins: Vec<String> = Vec::new();
            for project in &self.state.projects {
                let pin = self.place_of(&project.id).pin();
                if !pins.contains(&pin) {
                    pins.push(pin);
                }
            }
            pins.truncate(PINNED_AT_FIRST);
            self.state.pinned = Some(pins);
        }
    }

    /// Take a session off the sidebar. Its conversation stays, and an agent at work goes on: the
    /// session comes back when it wants the user.
    pub(super) fn close_session(&mut self, thread_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some((project, thread)) = self.state.thread(thread_id) else { return };
        let (project, blank) = (project.id.clone(), self.is_blank(thread, cx));
        let next = self.beside(thread_id);
        let active = self.active.as_deref() == Some(thread_id);
        if active && next.is_none() && blank {
            return;
        }
        if let Some(open) = &mut self.state.open_threads {
            open.retain(|id| id != thread_id);
        }
        if let Some(view) = self.threads.get(thread_id) {
            // Only an idle one; the next message starts it again.
            view.update(cx, |t, _| t.stop_idle_process());
        }
        if active {
            // Before moving on, which would look at a thread that's gone from the list.
            self.active = None;
            match next {
                Some(next) => self.open_thread(&next, window, cx),
                None => self.new_thread(&project, window, cx),
            }
        }
        self.save();
        cx.notify();
    }

    /// Close the session on show, as [`Self::close_session`] does, with a new thread in its place
    /// in the sidebar. One with only an unsent draft stays open, as nothing else leads back to it.
    pub(super) fn replace_session(&mut self, project_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let closing = self.active_thread().filter(|view| !view.read(cx).is_fresh()).zip(self.active.clone());
        let Some(new) = self.state.new_thread(project_id) else { return };
        if let Some((view, old)) = closing {
            if let Some(slot) = self.state.open_threads.iter_mut().flatten().find(|id| **id == old) {
                *slot = new.clone();
            }
            // Only an idle one: an agent at work goes on.
            view.update(cx, |t, _| t.stop_idle_process());
        }
        self.open_thread(&new, window, cx);
    }

    /// The session under this one in the sidebar, or else the one over it.
    pub(super) fn beside(&self, thread_id: &str) -> Option<String> {
        let open: Vec<&String> = self
            .state
            .open_threads
            .iter()
            .flatten()
            .filter(|id| *id == thread_id || self.state.thread(id).is_some_and(|(_, t)| !t.archived))
            .collect();
        let at = open.iter().position(|id| *id == thread_id)?;
        open.get(at + 1).or_else(|| open.get(at.checked_sub(1)?)).map(|id| id.to_string())
    }

    // ---------- pins ----------

    /// Where a project belongs: its ecosystem, or else itself. A worktree counts as its
    /// repository's.
    fn place_of(&self, project_id: &str) -> Place {
        let main = self.main_checkout_id(project_id).unwrap_or_else(|| project_id.to_string());
        match self.ecosystem_of.get(project_id).or_else(|| self.ecosystem_of.get(&main)) {
            Some(ecosystem) => Place::Ecosystem(ecosystem.clone()),
            None => Place::Project(main),
        }
    }

    /// The pinned places that are still there, in the sidebar's order.
    fn pinned(&self, cx: &App) -> Vec<Place> {
        let pins = self.state.pinned.iter().flatten().map(|pin| Place::from_pin(pin));
        pins.filter(|place| match place {
            Place::Project(id) => self.state.project(id).is_some(),
            Place::Ecosystem(id) => self.ecosystems.read(cx).get(id).is_some(),
        })
        .collect()
    }

    /// The pinned projects for the phone, which has no ecosystems: their projects stand in for them.
    pub(super) fn pinned_projects(&self, cx: &App) -> Vec<String> {
        let mut ids: Vec<String> = Vec::new();
        for place in self.pinned(cx) {
            let projects = match place {
                Place::Project(id) => vec![id],
                Place::Ecosystem(id) => {
                    let eco = self.ecosystems.read(cx).get(&id);
                    eco.iter().flat_map(|e| &e.members).map(|m| m.project.clone()).collect()
                }
            };
            for id in projects {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        ids
    }

    pub(crate) fn is_pinned(&self, place: &Place) -> bool {
        self.state.pinned.as_ref().is_some_and(|pins| pins.contains(&place.pin()))
    }

    pub(crate) fn toggle_pin(&mut self, place: &Place, cx: &mut Context<Self>) {
        let (pin, pins) = (place.pin(), self.state.pinned.get_or_insert_default());
        match pins.iter().position(|p| *p == pin) {
            Some(ix) => {
                pins.remove(ix);
            }
            None => pins.push(pin),
        }
        self.save();
        cx.notify();
    }

    /// Pin a project just added, unless it's a worktree of one TJ has or in an ecosystem.
    pub(super) fn pin_added(&mut self, project_id: &str) {
        if self.state.project(project_id).is_none_or(|p| self.listed_as(p).id != p.id) {
            return;
        }
        let place = self.place_of(project_id);
        if place == Place::Project(project_id.to_string())
            && !self.is_pinned(&place)
            && let Some(pins) = &mut self.state.pinned
        {
            pins.push(place.pin());
        }
    }

    /// A new ecosystem takes the place of its projects' pins.
    pub(super) fn pin_ecosystem(&mut self, id: &str) {
        let members: Vec<String> =
            self.ecosystem_of.iter().filter(|(_, eco)| *eco == id).map(|(project, _)| project.clone()).collect();
        let pin = Place::Ecosystem(id.into()).pin();
        let pins = self.state.pinned.get_or_insert_default();
        let at = pins.iter().position(|p| members.contains(p)).unwrap_or(pins.len());
        pins.insert(at, pin);
        pins.retain(|p| !members.contains(p));
        self.save();
    }

    /// Move the pin of the project on show, or of the ecosystem it's in.
    pub(super) fn move_pin_here(&mut self, up: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(place) = self.active_project_id().map(|id| self.place_of(&id)) else { return };
        if self.is_pinned(&place) {
            self.move_pin(&place, up, cx);
        } else {
            window.push_notification("This project isn't pinned. Ctrl+P in Ctrl+Space pins it.", cx);
        }
    }

    fn move_pin(&mut self, place: &Place, up: bool, cx: &mut Context<Self>) {
        // Among those shown, so a pin whose project is on another machine isn't stepped over.
        let shown: Vec<String> = self.pinned(cx).iter().map(Place::pin).collect();
        let Some(at) = shown.iter().position(|p| *p == place.pin()) else { return };
        let other = if up { at.checked_sub(1) } else { Some(at + 1) };
        let Some(other) = other.and_then(|ix| shown.get(ix)) else { return };
        let pins = self.state.pinned.get_or_insert_default();
        let index = |pin: &String| pins.iter().position(|p| p == pin);
        if let (Some(a), Some(b)) = (index(&shown[at]), index(other)) {
            pins.swap(a, b);
        }
        self.save();
        cx.notify();
    }

    // ---------- projects and their checkouts ----------

    pub(super) fn project_at(&self, path: &Path) -> Option<&Project> {
        self.state.projects.iter().find(|p| p.path == path)
    }

    /// When a session was last on show or messaged, to compare with others'.
    pub(super) fn last_used(&self, thread: &ThreadMeta) -> (Option<usize>, u64) {
        (self.visited_threads.iter().position(|id| *id == thread.id), thread.updated_at)
    }

    /// When a checkout was last used, by its sessions. `None` if it never was.
    pub(super) fn checkout_used(&self, path: &Path) -> Option<(Option<usize>, u64)> {
        self.project_at(path)?.threads.iter().filter(|t| !t.archived).map(|t| self.last_used(t)).max()
    }

    /// The checkouts of a project, its main one first.
    pub(super) fn checkouts_of(&self, project_id: &str) -> Option<(&Project, Vec<Checkout>)> {
        let path = &self.state.project(project_id)?.path;
        self.sidebar_groups().into_iter().find(|(_, trees)| trees.iter().any(|t| t.path == *path))
    }

    /// Open a project as it was left, in the checkout last used.
    pub(crate) fn open_last_used(&mut self, project_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some((header, trees)) = self.checkouts_of(project_id) else { return };
        let path = trees
            .iter()
            .filter_map(|t| Some((self.checkout_used(&t.path)?, &t.path)))
            .max_by_key(|(at, _)| *at)
            .map_or(&header.path, |(_, path)| path)
            .clone();
        self.open_checkout(&path, window, cx);
    }

    /// The project a session's project is listed as: its main checkout's, for a worktree. From what
    /// Git said last, as this is asked for every row drawn.
    pub(super) fn listed_as<'a>(&'a self, project: &'a Project) -> &'a Project {
        let trees = self.checkouts.values().find(|trees| trees.iter().any(|t| t.path == project.path));
        trees.into_iter().flatten().find_map(|t| self.project_at(&t.path)).unwrap_or(project)
    }

    pub(crate) fn place_name(&self, place: &Place, cx: &App) -> Option<String> {
        match place {
            Place::Project(id) => self.state.project(id).map(|p| p.name.clone()),
            Place::Ecosystem(id) => self.ecosystems.read(cx).get(id).map(|e| e.name.clone()),
        }
    }

    /// Start a thread in the checkout of a session or worktree picked in the switcher.
    pub(crate) fn new_thread_beside(
        &mut self,
        target: &crate::switcher::Target,
        project: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::switcher::Target;
        let known = match target {
            Target::Session(id) => self.state.thread(id).map(|(p, _)| p.id.clone()),
            Target::Checkout(path) => match self.project_at(path) {
                Some(project) => Some(project.id.clone()),
                // One not opened before starts with a new thread.
                None => return self.open_checkout(path, window, cx),
            },
            _ => None,
        };
        self.new_thread(known.as_deref().unwrap_or(project), window, cx);
    }

    /// "Project · branch", as a session's second line.
    pub(crate) fn session_place(&self, project: &Project) -> String {
        let tree = self.checkouts.values().flatten().find(|t| t.path == project.path);
        let name = &self.listed_as(project).name;
        match tree.and_then(|t| t.branch.as_ref()) {
            Some(branch) => format!("{name} · {branch}"),
            None => name.clone(),
        }
    }

    // ---------- keys ----------

    /// Next or previous session down the sidebar, wrapping round.
    pub(super) fn step_session(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        let open: Vec<String> = self.open_sessions().iter().map(|(_, t)| t.id.clone()).collect();
        if open.is_empty() {
            return;
        }
        let next = match open.iter().position(|id| self.active.as_ref() == Some(id)) {
            Some(at) => (at as isize + step).rem_euclid(open.len() as isize) as usize,
            None => 0,
        };
        if self.active.as_ref() != Some(&open[next]) {
            self.open_thread(&open[next], window, cx);
        }
    }

    /// The session with this number (from 1) in the sidebar.
    pub(crate) fn open_numbered(&mut self, number: usize, window: &mut Window, cx: &mut Context<Self>) {
        let id = number.checked_sub(1).and_then(|ix| Some(self.open_sessions().get(ix)?.1.id.clone()));
        if let Some(id) = id {
            self.open_thread(&id, window, cx);
        }
    }

    /// The next session that wants the user, down the sidebar from the one on show, then in any
    /// project: first those asking something not looked at yet, then those that finished or
    /// stopped since, then those looked at but still waiting for an answer.
    fn next_waiting(&self, cx: &App) -> Option<String> {
        let open: Vec<&ThreadMeta> = self.open_sessions().into_iter().map(|(_, t)| t).collect();
        let after = open.iter().position(|t| self.active.as_ref() == Some(&t.id)).map_or(0, |i| i + 1);
        let (before, rest) = open.split_at(after);
        let others = self.state.projects.iter().flat_map(|p| &p.threads).filter(|t| !t.archived);
        rest.iter()
            .chain(before)
            .copied()
            .chain(others)
            .filter(|t| self.active.as_ref() != Some(&t.id))
            .filter_map(|t| {
                let rank = match (self.session_state(t, cx)?, t.unseen.is_some()) {
                    (SessionState::NeedsYou, true) => 0,
                    (SessionState::Finished | SessionState::Stopped, _) => 1,
                    (SessionState::NeedsYou, false) => 2,
                    (SessionState::Working, _) => return None,
                };
                Some((rank, &t.id))
            })
            // The first of the lowest.
            .min_by_key(|(rank, _)| *rank)
            .map(|(_, id)| id.clone())
    }

    pub(super) fn open_next_waiting(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.next_waiting(cx) {
            Some(thread) => self.open_thread(&thread, window, cx),
            None => window.push_notification("No other session needs you.", cx),
        }
    }

    // ---------- drawing ----------

    /// The rows of the sidebar: the sessions under their label, then the pinned places. A session's index is its place in the list, plus one
    /// for the label.
    pub(super) fn sidebar_rows(&self, hover: Hsla, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let muted = cx.theme().sidebar_foreground.opacity(0.6);
        let label = |text: &'static str| {
            div()
                .flex_none()
                .px_4()
                .pt_2()
                .pb_1()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(muted)
                .child(text)
        };
        let mut rows = vec![label("OPEN").into_any_element()];
        for (ix, (project, thread)) in self.open_sessions().into_iter().enumerate() {
            rows.push(self.session_row(ix, project, thread, hover, window, cx));
        }
        rows.push(label("PINNED").pt_5().into_any_element());
        let mut places = self.pinned(cx);
        // One being renamed needs a row for its name.
        if let Some((RenameTarget::Project(id), _)) = &self.renaming
            && !places.contains(&Place::Project(id.clone()))
        {
            places.push(Place::Project(id.clone()));
        }
        rows.extend(places.into_iter().filter_map(|place| self.place_row(place, hover, cx)));
        rows.push(
            h_flex()
                .id("all-projects")
                .test_support()
                .flex_none()
                .mx_2()
                .px_2()
                .py_1()
                .gap_2()
                .rounded_md()
                .cursor_pointer()
                .text_sm()
                .text_color(muted)
                .hover(|el| el.bg(hover))
                .child(div().w(px(AVATAR_SIZE)).flex().justify_center().child(Icon::new(IconName::Ellipsis).xsmall()))
                .child(div().flex_1().child("All projects"))
                .children(crate::keybindings::label("find", cx).map(|key| div().text_xs().child(key)))
                .on_click(cx.listener(|this, _, window, cx| this.open_switcher(None, window, cx)))
                .into_any_element(),
        );
        rows
    }

    /// The text box a name is edited in, in place.
    fn rename_box(&self, target: &RenameTarget, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (_, input) = self.renaming.as_ref().filter(|(renaming, _)| renaming == target)?;
        Some(
            div()
                .flex_1()
                .min_w_0()
                .capture_action(cx.listener(|this, _: &gpui_kit::component::input::Escape, window, cx| {
                    this.finish_rename_by_key(false, window, cx);
                    cx.stop_propagation();
                }))
                .child(Input::new(input).xsmall())
                .child(crate::caret::overlay(input))
                .into_any_element(),
        )
    }

    fn session_row(
        &self,
        ix: usize,
        project: &Project,
        thread: &ThreadMeta,
        hover: Hsla,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let state = self.session_state(thread, cx);
        // The agent's mark says it's working, and Clawd's ✓ that it finished. The other states
        // are a word beside it.
        let theme = cx.theme();
        let (fg, muted, selected_bg) =
            (theme.sidebar_foreground, theme.sidebar_foreground.opacity(0.6), theme.selection);
        let selected = self.active.as_deref() == Some(thread.id.as_str());
        let title = thread.title.clone().unwrap_or_else(|| "New thread".into());
        let place = self.session_place(project);
        let shared = self.shared_files(&thread.id);
        let mut tip = format!("{title}\n{place} · {}", thread.agent.label());
        if let Some(shared) = &shared {
            tip.push_str(&shared.tip(&project.path));
        }
        let editing = self.rename_box(&RenameTarget::Thread(thread.id.clone()), cx);
        let main = self.listed_as(project);
        let agent_kind = self.threads.get(&thread.id).map_or(thread.agent, |t| t.read(cx).agent_kind);
        let agent = self.agent_mark(format!("session-agent-{}", thread.id), thread, agent_kind, fg, window, cx);
        let shown_by_mark = match state {
            Some(SessionState::Working) => true,
            Some(SessionState::Finished) => agent_kind == AgentKind::Claude,
            _ => false,
        };
        let state = state.filter(|_| !shown_by_mark).map(|state| {
            let color = state.color(cx);
            let mark = format!("thread-unseen-{}", thread.id);
            div()
                .id(SharedString::from(mark.clone()))
                .when(thread.unseen.is_some(), |el| el.debug_selector(move || mark))
                .flex_none()
                .text_xs()
                .text_color(color)
                .child(state.word())
        });
        let council = self.council_status(&thread.id, cx);
        let (open, close) = (thread.id.clone(), thread.id.clone());
        let group = SharedString::from(format!("session-row-{}", thread.id));
        let menu = self.session_menu(project, thread, cx);
        h_flex()
            .id(SharedString::from(format!("thread-{}", thread.id)))
            .test_support()
            .group(group.clone())
            .flex_none()
            .mx_2()
            .px_2()
            .py_1p5()
            .gap_2()
            .rounded_md()
            .cursor_pointer()
            .map(|el| if selected { el.bg(selected_bg) } else { el.hover(|el| el.bg(hover)) })
            .child(
                div()
                    .flex_none()
                    .w(px(10.))
                    .text_xs()
                    .text_color(muted)
                    .children((ix < 9).then(|| (ix + 1).to_string())),
            )
            .child(self.project_avatar(main, AVATAR_SIZE, cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(editing.unwrap_or_else(|| {
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .text_color(fg)
                                    .when(thread.unseen.is_some(), |el| el.font_weight(FontWeight::SEMIBOLD))
                                    .child(title)
                                    .into_any_element()
                            }))
                            .children(state)
                            .child(agent),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .text_xs()
                            .text_color(muted)
                            .map(|el| match shared.filter(|_| council.is_none()) {
                                Some(shared) => {
                                    let warning = cx.theme().warning;
                                    let mark = format!("session-shared-{}", thread.id);
                                    el.child(
                                        h_flex()
                                            .debug_selector(move || mark)
                                            .flex_1()
                                            .min_w_0()
                                            .gap_1()
                                            .text_color(warning)
                                            .child(Icon::new(IconName::TriangleAlert).xsmall().flex_none())
                                            .child(div().flex_1().min_w_0().truncate().child(shared.line())),
                                    )
                                }
                                None => el.child(div().flex_1().min_w_0().truncate().child(council.unwrap_or(place))),
                            })
                            .child(
                                div()
                                    .id(SharedString::from(format!("close-session-{}", thread.id)))
                                    .test_support()
                                    .flex_none()
                                    .invisible()
                                    .group_hover(group, |el| el.visible())
                                    .hover(|el| el.text_color(fg))
                                    .child(Icon::new(IconName::Close).xsmall())
                                    .tooltip(|window, cx| {
                                        let tip = crate::keybindings::tooltip("Close", "close_session", cx);
                                        Tooltip::new(tip).build(window, cx)
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.close_session(&close, window, cx)
                                    })),
                            ),
                    ),
            )
            .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                // A double click renames, as in a file manager.
                if event.click_count() >= 2 {
                    this.start_rename(&open, window, cx);
                } else {
                    this.open_thread(&open, window, cx);
                }
            }))
            .context_menu(menu)
            .into_any_element()
    }

    fn session_menu(
        &self,
        project: &Project,
        thread: &ThreadMeta,
        cx: &mut Context<Self>,
    ) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
        type Act = fn(&mut Workspace, &str, &mut Window, &mut Context<Workspace>);
        let (workspace, id, project) = (cx.entity(), thread.id.clone(), project.id.clone());
        move |menu, window, menu_cx| {
            let entity = menu_cx.entity();
            workspace.update(menu_cx, |w, cx| w.watch_sidebar_menu(&entity, window, cx));
            let item = |label: &'static str, act: Act| {
                let (workspace, id) = (workspace.clone(), id.clone());
                PopupMenuItem::new(label)
                    .on_click(move |_, window, cx| workspace.update(cx, |w, cx| act(w, &id, window, cx)))
            };
            let (owner, project) = (workspace.clone(), project.clone());
            menu.item(item("Close", |w, id, window, cx| w.close_session(id, window, cx)))
                .item(item("Rename", |w, id, window, cx| w.start_rename(id, window, cx)))
                .item(item("Archive", |w, id, window, cx| w.set_archived(id, true, window, cx)))
                .item(item("Delete…", |w, id, window, cx| w.confirm_delete_thread(id, window, cx)))
                .separator()
                .submenu("Project", window, menu_cx, move |menu, window, cx| {
                    Self::project_menu(menu, &project, &owner, window, cx)
                })
        }
    }

    /// What can be done with a project, or the worktree of one with this id. What's set once and left
    /// is a level down.
    fn project_menu(
        menu: PopupMenu,
        id: &str,
        workspace: &Entity<Self>,
        window: &mut Window,
        cx: &mut Context<PopupMenu>,
    ) -> PopupMenu {
        type Act = fn(&mut Workspace, &str, &mut Window, &mut Context<Workspace>);
        let main = workspace.read(cx).main_checkout_id(id).unwrap_or_else(|| id.to_string());
        let owner = workspace.clone();
        let item = move |label: &'static str, id: &str, act: Act| {
            let (workspace, id) = (owner.clone(), id.to_string());
            PopupMenuItem::new(label)
                .on_click(move |_, window, cx| workspace.update(cx, |w, cx| act(w, &id, window, cx)))
        };
        let images = workspace.update(cx, |w, cx| w.image_choices(&main, cx));
        let (git, linked) = workspace.read(cx).git_checkout(id);
        let in_ecosystem = workspace.read(cx).ecosystem_for(id).is_some();
        let menu = menu
            .item(item("New thread", id, |w, id, window, cx| w.new_thread(id, window, cx)))
            .when(git, |menu| {
                menu.item(item("New thread in worktree…", id, |w, id, window, cx| {
                    w.open_worktree_dialog(id, window, cx)
                }))
            })
            .item(item("Sessions and branches…", &main, |w, id, window, cx| {
                w.open_switcher(Some(Place::Project(id.into())), window, cx)
            }))
            .item(item("Notes", id, |w, id, window, cx| w.open_project_notes(id, window, cx)))
            .when(in_ecosystem, |menu| {
                menu.item(item("Open ecosystem", id, |w, id, window, cx| w.open_ecosystem_of(id, window, cx)))
            })
            .separator()
            .item(item("Rename", &main, |w, id, window, cx| w.start_rename_project(id, window, cx)));
        let (setup, project) = (item.clone(), id.to_string());
        menu.submenu("Set up", window, cx, move |menu, _, _| {
            let menu = menu
                .item(setup("Project commands…", &project, |w, id, window, cx| w.edit_commands(id, window, cx)))
                .when(!in_ecosystem, |menu| {
                    menu.item(setup("New ecosystem…", &project, |w, id, window, cx| {
                        w.open_ecosystem_of(id, window, cx)
                    }))
                })
                .separator();
            images.add_to(menu)
        })
        .when(linked, |menu| {
            menu.item(item("Remove worktree…", id, |w, id, window, cx| w.open_remove_worktree(id, window, cx)))
        })
        .item(item("Remove from TJ…", &main, |w, id, window, cx| w.confirm_remove_project(id, window, cx)))
    }

    /// The items that move and unpin a place, or pin it, at the end of its menu.
    fn pin_items(menu: PopupMenu, place: &Place, workspace: &Entity<Self>, cx: &App) -> PopupMenu {
        type Act = fn(&mut Workspace, &Place, &mut Context<Workspace>);
        let item = |label: &'static str, act: Act| {
            let (workspace, place) = (workspace.clone(), place.clone());
            PopupMenuItem::new(label).on_click(move |_, _, cx| workspace.update(cx, |w, cx| act(w, &place, cx)))
        };
        if !workspace.read(cx).is_pinned(place) {
            return menu.item(item("Pin", |w, place, cx| w.toggle_pin(place, cx)));
        }
        menu.item(item("Move up", |w, place, cx| w.move_pin(place, true, cx)))
            .item(item("Move down", |w, place, cx| w.move_pin(place, false, cx)))
            .item(item("Unpin", |w, place, cx| w.toggle_pin(place, cx)))
    }

    /// One line for a project or ecosystem. A click goes to the project's latest session, or looks
    /// inside the ecosystem, in the switcher.
    fn place_row(&self, place: Place, hover: Hsla, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = cx.theme();
        let (fg, muted) = (theme.sidebar_foreground, theme.sidebar_foreground.opacity(0.6));
        let here = self.active_project().map(|p| self.listed_as(p)).is_some_and(|p| match &place {
            Place::Project(id) => p.id == *id,
            Place::Ecosystem(id) => self.ecosystem_of.get(&p.id) == Some(id),
        });
        let (row_id, name, mark, editing) = match &place {
            Place::Project(id) => {
                let project = self.state.project(id)?;
                let editing = self.rename_box(&RenameTarget::Project(id.clone()), cx);
                (format!("project-{id}"), project.name.clone(), self.project_avatar(project, AVATAR_SIZE, cx), editing)
            }
            Place::Ecosystem(id) => {
                let icon = div()
                    .flex_none()
                    .size(px(AVATAR_SIZE))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(Icon::new(IconName::Workflow).small());
                let name = self.ecosystems.read(cx).get(id)?.name.clone();
                (format!("ecosystem-{id}"), name, icon.into_any_element(), None)
            }
        };
        let group = SharedString::from(format!("{row_id}-row"));
        let actions = match &place {
            Place::Project(id) => {
                let pending = self.notes.read(cx).pending(id);
                let (notes, new) = (id.clone(), id.clone());
                Some(
                    h_flex()
                        .flex_none()
                        .when(pending > 0, |el| {
                            el.child(
                                Button::new(SharedString::from(format!("project-notes-{id}")))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::StickyNote)
                                    .label(pending.to_string())
                                    .tooltip(format!("{pending} note{} to do", if pending == 1 { "" } else { "s" }))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.open_project_notes(&notes, window, cx)
                                    })),
                            )
                        })
                        .child(
                            div().invisible().group_hover(group.clone(), |el| el.visible()).child(
                                Button::new(SharedString::from(format!("new-thread-{id}")))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Plus)
                                    .tooltip("New thread")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.new_thread(&new, window, cx)
                                    })),
                            ),
                        ),
                )
            }
            Place::Ecosystem(_) => None,
        };
        let (workspace, menu_place, renaming) = (cx.entity(), place.clone(), editing.is_some());
        Some(
            h_flex()
                .id(SharedString::from(row_id))
                .test_support()
                .group(group)
                .flex_none()
                .mx_2()
                .px_2()
                .h(px(30.))
                .gap_2()
                .rounded_md()
                .cursor_pointer()
                .text_sm()
                .text_color(if here { fg } else { muted })
                .hover(|el| el.bg(hover))
                .child(mark)
                .child(editing.unwrap_or_else(|| div().flex_1().min_w_0().truncate().child(name).into_any_element()))
                .children(actions)
                .when(!renaming, |el| {
                    el.on_click(cx.listener(move |this, _, window, cx| match &place {
                        Place::Project(id) => this.open_last_used(id, window, cx),
                        Place::Ecosystem(_) => this.open_switcher(Some(place.clone()), window, cx),
                    }))
                })
                .context_menu(move |menu, window, menu_cx| {
                    let entity = menu_cx.entity();
                    workspace.update(menu_cx, |w, cx| w.watch_sidebar_menu(&entity, window, cx));
                    match &menu_place {
                        Place::Project(id) => {
                            let menu = Self::project_menu(menu, id, &workspace, window, menu_cx).separator();
                            Self::pin_items(menu, &menu_place, &workspace, menu_cx)
                        }
                        Place::Ecosystem(id) => {
                            let menu = Self::ecosystem_menu(menu, id, &workspace).separator();
                            Self::pin_items(menu, &menu_place, &workspace, menu_cx)
                        }
                    }
                })
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{Place, SessionState, Workspace};
    use crate::attention::{Attention, AttentionKind};
    use crate::ecosystem::Member;
    use crate::store::{Paths, State};
    use crate::switcher::{Line, Target};
    use crate::workspace::Checkout;
    use crate::workspace::tests::open_quiet;
    use gpui_kit::component::WindowExt as _;
    use gpui_kit::{Entity, SharedString, TestAppContext, VisualTestContext, test::TestWindowExt as _};

    /// The demo project and `other`, with a session in each that something was said in, and the
    /// demo's on show.
    fn two_sessions(cx: &mut TestAppContext) -> (VisualTestContext, Entity<Workspace>, Paths, [String; 2]) {
        let (window, workspace, paths, root) = open_quiet(cx);
        let mut cx = VisualTestContext::from_window(window, cx);
        let ids = workspace.update_in(&mut cx, |w, window, cx| {
            // Keep the checkouts as the tests set them.
            w.dirty_checking = true;
            let first = w.active.clone().unwrap();
            name(w, &first, "First", cx);
            let path = root.with_file_name("other");
            std::fs::create_dir_all(&path).unwrap();
            w.add_project(&path, window, cx);
            let second = w.active.clone().unwrap();
            name(w, &second, "Second", cx);
            // The first above the second, however they came to be listed.
            w.bump(&first);
            [first, second]
        });
        settle(&mut cx);
        workspace.update_in(&mut cx, |w, window, cx| w.open_thread(&ids[0], window, cx));
        settle(&mut cx);
        (cx, workspace, paths, ids)
    }

    fn name(w: &mut Workspace, id: &str, title: &str, cx: &mut gpui_kit::Context<Workspace>) {
        // Something was said in it.
        w.threads[id].update(cx, |t, cx| {
            t.handle(crate::agent::AgentEvent::TextStarted, cx);
            t.handle(crate::agent::AgentEvent::TextDelta("Hello".into()), cx);
        });
        w.rename_thread(id, title, cx);
        w.state.thread_mut(id).unwrap().title = Some(title.into());
    }

    fn settle(cx: &mut VisualTestContext) {
        cx.background_executor.advance_clock(std::time::Duration::from_millis(500));
        cx.run_until_parked();
        cx.update(|window, cx| window.render_frame(cx));
    }

    fn press(keys: &str, cx: &mut VisualTestContext) {
        cx.simulate_keystrokes(keys);
        settle(cx);
    }

    fn click(id: &str, cx: &mut VisualTestContext) {
        let id = SharedString::from(id.to_string());
        cx.update(|window, cx| window.click(id, cx));
        settle(cx);
    }

    fn there(id: &str, cx: &mut VisualTestContext) -> bool {
        let id = SharedString::from(id.to_string());
        cx.update(|window, _| window.try_find(id).is_some())
    }

    fn active(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> String {
        workspace.read_with(cx, |w, _| w.active.clone().unwrap())
    }

    fn open(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Vec<String> {
        workspace.read_with(cx, |w, _| w.open_sessions().iter().map(|(_, t)| t.id.clone()).collect())
    }

    fn mark(workspace: &Entity<Workspace>, id: &str, kind: AttentionKind, cx: &mut VisualTestContext) {
        workspace.update(cx, |w, cx| {
            w.state.thread_mut(id).unwrap().unseen = Some(Attention { kind, detail: String::new(), at: 1 });
            cx.notify();
        });
    }

    #[gpui_kit::test]
    fn looking_at_sessions_moves_none_and_they_are_reached_by_step_number_and_click(cx: &mut TestAppContext) {
        let (mut cx, workspace, paths, [first, second]) = two_sessions(cx);
        let cx = &mut cx;
        let listed = open(&workspace, cx);
        assert_eq!(listed, [first.clone(), second.clone()]);
        for (key, expected) in [
            ("ctrl-alt-j", &second),
            ("ctrl-alt-j", &first),
            ("ctrl-alt-k", &second),
            ("ctrl-1", &first),
            ("ctrl-2", &second),
            // There's no third.
            ("ctrl-3", &second),
        ] {
            press(key, cx);
            assert_eq!(&active(&workspace, cx), expected, "{key}");
            assert_eq!(open(&workspace, cx), listed, "nothing moves");
        }
        click(&format!("thread-{first}"), cx);
        assert_eq!(active(&workspace, cx), first);
        assert_eq!(State::load(&paths).unwrap().open_threads, Some(listed));
    }

    #[gpui_kit::test]
    fn a_new_thread_joins_the_list_and_goes_if_left_blank(cx: &mut TestAppContext) {
        let (mut cx, workspace, _, [first, second]) = two_sessions(cx);
        let cx = &mut cx;
        // As a project's + does.
        let start = |cx: &mut VisualTestContext| {
            workspace.update_in(cx, |w, window, cx| {
                let project = w.active_project_id().unwrap();
                w.new_thread(&project, window, cx)
            });
            settle(cx);
        };
        start(cx);
        let blank = active(&workspace, cx);
        assert_eq!(open(&workspace, cx), [blank.clone(), first.clone(), second.clone()]);
        press("ctrl-2", cx);
        assert_eq!(open(&workspace, cx), [first.clone(), second.clone()], "left without a word");

        // One with something typed in its prompt box stays.
        start(cx);
        let draft = active(&workspace, cx);
        assert_ne!(draft, first);
        let view = workspace.read_with(cx, |w, _| w.active_thread().unwrap());
        view.update_in(cx, |t, window, cx| t.set_prompt("Half a thought", window, cx));
        press("ctrl-2", cx);
        assert_eq!(open(&workspace, cx), [draft, first, second]);
    }

    #[gpui_kit::test]
    fn the_new_thread_key_closes_the_session_on_show_and_takes_its_place(cx: &mut TestAppContext) {
        let (mut cx, workspace, paths, [first, second]) = two_sessions(cx);
        let cx = &mut cx;
        press("ctrl-2", cx);
        press("ctrl-shift-o", cx);
        let new = active(&workspace, cx);
        assert!(new != first && new != second);
        assert_eq!(open(&workspace, cx), [first.clone(), new.clone()]);
        assert_eq!(State::load(&paths).unwrap().open_threads, Some(vec![first.clone(), new.clone()]));
        let kept = workspace.read_with(cx, |w, _| w.state.thread(&second).is_some_and(|(_, t)| !t.archived));
        assert!(kept, "closed, not archived or deleted");

        // A draft left behind another tab isn't closed with it.
        let view = workspace.read_with(cx, |w, _| w.active_thread().unwrap());
        view.update_in(cx, |t, window, cx| t.set_prompt("Half a thought", window, cx));
        press("ctrl-shift-g", cx);
        press("ctrl-shift-o", cx);
        let newest = active(&workspace, cx);
        assert_ne!(newest, new);
        assert_eq!(open(&workspace, cx), [newest, first, new]);
    }

    #[gpui_kit::test]
    fn activity_takes_a_session_to_the_top(cx: &mut TestAppContext) {
        use crate::thread::{ThreadNeedsYou, ThreadSent};
        let (mut cx, workspace, paths, [first, second]) = two_sessions(cx);
        let cx = &mut cx;
        // Its agent finishes, out of sight.
        let view = |id: &str, cx: &mut VisualTestContext| workspace.read_with(cx, |w, _| w.threads[id].clone());
        let done = || ThreadNeedsYou { kind: AttentionKind::Finished, detail: String::new() };
        view(&second, cx).update(cx, |_, cx| cx.emit(done()));
        settle(cx);
        assert_eq!(open(&workspace, cx), [second.clone(), first.clone()]);
        assert_eq!(active(&workspace, cx), first, "the one on show stays on show");

        // A message is sent.
        view(&first, cx).update(cx, |_, cx| cx.emit(ThreadSent));
        settle(cx);
        assert_eq!(open(&workspace, cx), [first.clone(), second.clone()]);

        // The one on show finishes too, and the order is kept.
        press("ctrl-2", cx);
        view(&second, cx).update(cx, |_, cx| cx.emit(done()));
        settle(cx);
        assert_eq!(open(&workspace, cx), [second.clone(), first.clone()]);
        assert_eq!(State::load(&paths).unwrap().open_threads, Some(vec![second, first]));
    }

    #[gpui_kit::test]
    fn a_closed_session_goes_to_the_one_beside_it_and_returns_when_it_wants_the_user(cx: &mut TestAppContext) {
        let (mut cx, workspace, _, [first, second]) = two_sessions(cx);
        let cx = &mut cx;
        press("ctrl-alt-q", cx);
        assert_eq!((active(&workspace, cx), open(&workspace, cx)), (second.clone(), vec![second.clone()]));
        assert!(workspace.read_with(cx, |w, _| w.state.thread(&first).is_some_and(|(_, t)| !t.archived)));

        workspace.update(cx, |w, cx| {
            let event = crate::thread::ThreadNeedsYou { kind: AttentionKind::Finished, detail: String::new() };
            w.needs_you(&first, &event, cx);
        });
        settle(cx);
        assert_eq!(open(&workspace, cx), [first.clone(), second.clone()]);
        // By its button, there while the pointer is on its row, with another on show.
        let row = SharedString::from(format!("thread-{first}"));
        let spot = cx.update(|window, _| window.try_find(row).unwrap().bounds().center());
        cx.simulate_mouse_move(spot, None, gpui_kit::Modifiers::default());
        settle(cx);
        click(&format!("close-session-{first}"), cx);
        assert_eq!((active(&workspace, cx), open(&workspace, cx)), (second.clone(), vec![second.clone()]));

        // Closing the last leaves a new thread in its project, which closing does nothing to.
        press("ctrl-alt-q", cx);
        let blank = active(&workspace, cx);
        assert_ne!(blank, second);
        press("ctrl-alt-q", cx);
        assert_eq!((active(&workspace, cx), open(&workspace, cx)), (blank.clone(), vec![blank]));
    }

    #[gpui_kit::test]
    fn the_waiting_key_goes_to_questions_first_then_to_what_finished(cx: &mut TestAppContext) {
        let (mut cx, workspace, _, [first, second]) = two_sessions(cx);
        let cx = &mut cx;
        press("ctrl-alt-i", cx);
        assert_eq!(active(&workspace, cx), first, "nothing to go to");
        // One that isn't open counts too.
        let third = workspace.update(cx, |w, _| {
            let project = w.active_project_id().unwrap();
            w.state.new_thread(&project).unwrap()
        });
        mark(&workspace, &second, AttentionKind::Finished, cx);
        mark(&workspace, &third, AttentionKind::Question, cx);
        let state = |id: &str, cx: &mut VisualTestContext| {
            workspace.read_with(cx, |w, cx| w.session_state(w.state.thread(id).unwrap().1, cx))
        };
        assert_eq!(state(&second, cx), Some(SessionState::Finished));
        assert_eq!(state(&third, cx), Some(SessionState::NeedsYou));
        for expected in [&third, &second, &second] {
            press("ctrl-alt-i", cx);
            assert_eq!(&active(&workspace, cx), expected);
        }
        assert_eq!(state(&second, cx), Some(SessionState::Working), "looked at, and still at it");
    }

    #[gpui_kit::test]
    fn clawd_acts_out_what_a_session_is_up_to(cx: &mut TestAppContext) {
        use crate::{agent::AgentEvent, clawd::Pose, thread::Status};
        let (mut cx, workspace, _, [_, second]) = two_sessions(cx);
        let cx = &mut cx;
        let pose = |cx: &mut VisualTestContext| {
            settle(cx);
            workspace.read_with(cx, |w, cx| w.clawd_pose(w.state.thread(&second).unwrap().1, cx))
        };
        let view = workspace.read_with(cx, |w, _| w.threads[&second].clone());
        view.update(cx, |t, _| t.status = Status::Running);
        assert_eq!(pose(cx), Pose::Working);
        view.update(cx, |t, _| t.status = Status::AwaitingApproval);
        assert_eq!(pose(cx), Pose::Asking);
        view.update(cx, |t, _| t.status = Status::Idle);
        assert_eq!(pose(cx), Pose::Idle);

        // A shell left going shows once the turn is over, until it ends.
        view.update(cx, |t, cx| {
            let input = serde_json::json!({ "command": "npm run dev", "run_in_background": true });
            t.handle(AgentEvent::ToolStarted { id: "dev".into(), name: "Bash".into(), input }, cx);
            t.status = Status::Idle;
        });
        assert_eq!(pose(cx), Pose::Background);
        // News comes first: it's done, until looked at.
        mark(&workspace, &second, AttentionKind::Finished, cx);
        assert_eq!(pose(cx), Pose::Done);
        workspace.update(cx, |w, _| w.state.thread_mut(&second).unwrap().unseen = None);
        view.update(cx, |t, cx| {
            let (tool_use_id, status) = ("dev".into(), "completed".into());
            t.handle(AgentEvent::SubagentFinished { tool_use_id, status, summary: None, output_file: None }, cx);
        });
        assert_eq!(pose(cx), Pose::Idle);
        mark(&workspace, &second, AttentionKind::Stopped, cx);
        assert_eq!(pose(cx), Pose::Stopped);
    }

    #[gpui_kit::test]
    fn pins_keep_their_order_and_an_ecosystem_takes_its_projects_place(cx: &mut TestAppContext) {
        let (mut cx, workspace, paths, _) = two_sessions(cx);
        let cx = &mut cx;
        let ids: Vec<String> = workspace.read_with(cx, |w, _| {
            ["demo-project", "other"]
                .map(|name| w.state.projects.iter().find(|p| p.name == name).unwrap().id.clone())
                .to_vec()
        });
        let pinned = |cx: &mut VisualTestContext| workspace.read_with(cx, |w, cx| w.pinned(cx));
        let project = |ix: usize| Place::Project(ids[ix].clone());
        assert_eq!(pinned(cx), [project(0), project(1)], "an added project is pinned");
        workspace.update(cx, |w, cx| w.move_pin(&project(1), true, cx));
        assert_eq!(pinned(cx), [project(1), project(0)]);
        workspace.update(cx, |w, cx| w.toggle_pin(&project(1), cx));
        settle(cx);
        assert_eq!(pinned(cx), [project(0)]);
        assert!(!there(&format!("project-{}", ids[1]), cx), "off the sidebar");
        assert_eq!(State::load(&paths).unwrap().pinned, Some(vec![ids[0].clone()]));

        let eco = workspace.update(cx, |w, cx| {
            let members = ids.iter().map(|id| Member { project: id.clone(), role: String::new() }).collect();
            let eco = w.ecosystems.update(cx, |s, cx| s.save(None, "Both", members, cx)).unwrap();
            w.sync_ecosystems(cx);
            w.pin_ecosystem(&eco);
            eco
        });
        assert_eq!(pinned(cx), [Place::Ecosystem(eco)]);
    }

    #[gpui_kit::test]
    fn commands_are_found_and_run_from_the_switcher(cx: &mut TestAppContext) {
        let (mut cx, workspace, _, _) = two_sessions(cx);
        let cx = &mut cx;
        press("ctrl-space", cx);
        assert!(!there("switcher-command-toggle_sidebar", cx), "not before anything is typed");
        cx.simulate_input("hide sidebar");
        settle(cx);
        assert!(there("switcher-command-toggle_sidebar", cx));
        press("enter", cx);
        assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));
        assert!(!there("sidebar", cx), "it ran");
        press("ctrl-shift-s", cx);
        assert!(there("sidebar", cx), "and the keyboard is back in the window");

        // `>` lists commands alone, a pane's among them.
        press("ctrl-space", cx);
        cx.simulate_input(">split");
        settle(cx);
        assert!(there("switcher-command-split_right", cx) && !there("switcher-command-toggle_sidebar", cx));
        press("escape", cx);

        // One that has no place to run now isn't offered.
        press("ctrl-space", cx);
        cx.simulate_input(">terminal's selection");
        settle(cx);
        assert!(!there("switcher-command-send_to_agent", cx), "no terminal has the keyboard");
        press("escape", cx);
        let _ = workspace;
    }

    /// The titles of the switcher's rows.
    fn rows(
        workspace: &Entity<Workspace>,
        place: Option<&Place>,
        typed: &str,
        cx: &mut VisualTestContext,
    ) -> Vec<String> {
        let words: Vec<&str> = typed.split_whitespace().collect();
        workspace.read_with(cx, |w, cx| {
            let lines = w.switcher_lines(place, &words, Vec::new(), cx).into_iter();
            lines
                .filter_map(|line| match line {
                    Line::Row(row) => Some(row.title),
                    Line::Label(_) => None,
                })
                .collect()
        })
    }

    #[gpui_kit::test]
    fn the_switcher_flips_between_two_sessions_and_finds_anything_typed(cx: &mut TestAppContext) {
        let (mut cx, workspace, _, [first, second]) = two_sessions(cx);
        let cx = &mut cx;
        // The session before this one leads; the one on show isn't offered.
        assert_eq!(rows(&workspace, None, "", cx)[..1], ["Second"]);
        for expected in [&second, &first] {
            press("ctrl-space", cx);
            press("enter", cx);
            assert_eq!(&active(&workspace, cx), expected);
        }
        let focused = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                let thread = workspace.read(cx).active_thread().unwrap();
                thread.read(cx).prompt_focus(cx).is_focused(window)
            })
        };
        assert!(focused(cx), "the session has the keyboard");

        assert_eq!(rows(&workspace, None, "other", cx)[0], "other", "a project by its name");
        assert!(rows(&workspace, None, "other", cx).contains(&"Second".to_string()), "and what's in it");
        press("ctrl-space", cx);
        cx.simulate_input("sec");
        press("enter", cx);
        assert_eq!(active(&workspace, cx), second);
        assert!(focused(cx));

        // Its own shortcut and Escape close it, opening nothing; Ctrl+1 opens the sidebar's first.
        for close in ["ctrl-space", "escape"] {
            press("ctrl-space", cx);
            assert!(cx.update(|window, cx| window.has_active_dialog(cx)));
            press(close, cx);
            assert!(!cx.update(|window, cx| window.has_active_dialog(cx)), "{close}");
            assert_eq!(active(&workspace, cx), second);
        }
        press("ctrl-space", cx);
        press("ctrl-1", cx);
        assert_eq!(active(&workspace, cx), first);
        assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));
        press("ctrl-alt-j", cx);
        assert_eq!(active(&workspace, cx), second, "the window's keys work after it");
    }

    #[gpui_kit::test]
    fn the_switcher_looks_inside_a_project_and_starts_threads_there(cx: &mut TestAppContext) {
        let (mut cx, workspace, _, [first, second]) = two_sessions(cx);
        let cx = &mut cx;
        let (demo, other) = workspace.update(cx, |w, _| {
            let project = |id: &str| w.state.thread(id).unwrap().0.clone();
            let (demo, other) = (project(&first), project(&second));
            let tree = |path: &std::path::Path, branch: &str| Checkout {
                path: path.to_owned(),
                branch: Some(branch.into()),
                status: crate::changes::CheckoutStatus::Clean,
            };
            let side = demo.path.with_file_name("side");
            std::fs::create_dir_all(&side).unwrap();
            w.checkouts.insert(demo.path.clone(), vec![tree(&demo.path, "main"), tree(&side, "feat/side")]);
            (demo, other)
        });
        let inside = rows(&workspace, Some(&Place::Project(demo.id.clone())), "", cx);
        assert_eq!(inside, ["New thread", "New thread in a new worktree…", "main", "feat/side", "First"]);
        assert_eq!(rows(&workspace, None, "side", cx), ["feat/side"], "worktrees are found from anywhere");

        // A pinned project's row goes to its latest session.
        click(&format!("project-{}", other.id), cx);
        assert_eq!(active(&workspace, cx), second);
        press("ctrl-1", cx);
        // Backspace comes back out of a project to everything.
        let place = Place::Project(other.id.clone());
        workspace.update_in(cx, |w, window, cx| w.open_switcher(Some(place), window, cx));
        settle(cx);
        assert!(there("switcher-inside", cx) && there("switcher-new-thread", cx));
        press("backspace", cx);
        assert!(!there("switcher-inside", cx) && !there("switcher-new-thread", cx));
        // Tab goes in, from what's typed, and leaves the box empty.
        cx.simulate_input("other");
        press("tab", cx);
        assert!(there("switcher-inside", cx) && there("switcher-new-thread", cx));
        press("enter", cx);
        let new = workspace.read_with(cx, |w, _| w.active_project_id());
        assert_eq!(new, Some(other.id.clone()));
        assert_ne!(active(&workspace, cx), second, "its first row starts a thread");

        // Enter on a project goes back to it as it was left; Ctrl+Enter starts a thread.
        press("ctrl-1", cx);
        press("ctrl-space", cx);
        cx.simulate_input("demo-project");
        press("ctrl-enter", cx);
        assert_eq!(workspace.read_with(cx, |w, _| w.active_project_id()), Some(demo.id.clone()));
        assert_ne!(active(&workspace, cx), first);
        press("ctrl-2", cx);
        press("ctrl-space", cx);
        cx.simulate_input("other");
        // Ctrl+P takes it off the sidebar.
        press("ctrl-p", cx);
        assert!(!workspace.read_with(cx, |w, _| w.is_pinned(&Place::Project(other.id.clone()))));
        press("escape", cx);

        // An unopened worktree becomes a project of its own, listed under its repository's name.
        press("ctrl-space", cx);
        cx.simulate_input("side");
        press("enter", cx);
        workspace.read_with(cx, |w, cx| {
            let project = w.active_project().unwrap();
            assert_eq!(w.session_place(project), "demo-project · feat/side");
            assert_eq!(w.pinned(cx), [Place::Project(demo.id.clone())], "it isn't pinned");
            let found = w.switcher_lines(None, &["demo-project"], Vec::new(), cx);
            let Line::Row(row) = &found[0] else { panic!("a label among what's found") };
            assert_eq!(row.target, Target::Project(demo.id.clone()));
        });
    }

    #[gpui_kit::test]
    fn menus_history_and_pins_have_keys(cx: &mut TestAppContext) {
        use crate::{agent::PermissionMode, workspace};
        let (mut cx, workspace, _, [first, _]) = two_sessions(cx);
        let cx = &mut cx;
        workspace.update_in(cx, |w, window, cx| w.open_thread(&first, window, cx));
        settle(cx);
        let thread = workspace.read_with(cx, |w, _| w.threads[&first].clone());
        let typing =
            |cx: &mut VisualTestContext| cx.update(|window, cx| thread.read(cx).prompt_focus(cx).is_focused(window));
        let mode = |cx: &mut VisualTestContext| thread.read_with(cx, |t, _| t.mode);
        assert!(typing(cx));

        // Each menu takes the keyboard and gives it back.
        for key in ["ctrl-alt-o", "ctrl-alt-u", "ctrl-alt-p"] {
            press(key, cx);
            assert!(!typing(cx), "{key} opens a menu");
            press("escape", cx);
            assert!(typing(cx), "Escape after {key} goes back to the prompt");
        }
        assert_eq!(mode(cx), PermissionMode::Ask);
        press("ctrl-alt-p", cx);
        press("down", cx);
        press("down", cx);
        press("enter", cx);
        assert_ne!(mode(cx), PermissionMode::Ask, "picked by key");
        assert!(typing(cx));

        // From another tab, the agent comes to the front first.
        workspace.update_in(cx, |w, window, cx| w.open_notes(window, cx));
        settle(cx);
        assert!(!typing(cx));
        press("ctrl-alt-o", cx);
        press("escape", cx);
        assert!(typing(cx));

        cx.dispatch_action(workspace::ProjectHistory);
        settle(cx);
        assert!(cx.update(|window, cx| window.has_active_dialog(cx)));
        press("escape", cx);

        let pins = |cx: &mut VisualTestContext| workspace.read_with(cx, |w, cx| w.pinned(cx));
        let here = workspace.read_with(cx, |w, _| Place::Project(w.active_project_id().unwrap()));
        let before = pins(cx);
        assert_eq!((before.len(), &before[0]), (2, &here));
        cx.dispatch_action(workspace::PinDown);
        assert_eq!(pins(cx)[1], here);
        cx.dispatch_action(workspace::PinUp);
        assert_eq!(pins(cx), before);
    }
}
