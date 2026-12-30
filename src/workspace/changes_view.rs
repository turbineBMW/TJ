//! The Changes tab: shipping what's in the project folder, a step at a time. **Review** is the
//! uncommitted files beside their diff, **Commit** adds the message and the project's checks,
//! **Pull request** publishes the branch (or shows the one it's on), then **Checks** and **Merge**
//! follow it on GitHub. The tab opens on the step the branch has reached.
//!
//! Every step that changes something outside TJ is its own key press: a held key never runs on
//! through checks, commit and publication.
use super::Workspace;
use crate::{
    changes::{self, ChangeKind, ProjectChanges, ReviewView},
    delivery::{self, Commands, Entry, Job, Reach, Snapshot},
    fix_prompt,
    github::{ChecksState, Destination, PrState},
    github_view::{BranchPart, BranchPr, GitHubView},
    helper,
    pr_draft::{self, Brief},
    terminal::{TerminalExited, TerminalView},
};
use gpui_kit::{
    TestSupportExt as _,
    assets::IconName,
    base::{h_flex, v_flex},
    component::{
        ActiveTheme as _, Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::{Input, InputState, Textarea, TextareaState},
    },
    prelude::FluentBuilder as _,
    *,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    path::PathBuf,
};

/// How wide the file list is beside the diff.
const LIST_WIDTH: f32 = 300.0;
/// Narrower than this, the list goes above the diff.
const NARROW_WIDTH: f32 = 720.0;
/// What [`ChangesView::fill`] calls the pull request's description.
const DESCRIPTION: &str = "description";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Step {
    Review,
    Commit,
    PullRequest,
    Checks,
    Merge,
}

impl Step {
    const ALL: [Step; 5] = [Step::Review, Step::Commit, Step::PullRequest, Step::Checks, Step::Merge];

    fn id(self) -> &'static str {
        match self {
            Step::Review => "step-review",
            Step::Commit => "step-commit",
            Step::PullRequest => "step-pull-request",
            Step::Checks => "step-checks",
            Step::Merge => "step-merge",
        }
    }

    /// The part of the branch's pull request it shows.
    fn part(self) -> Option<BranchPart> {
        match self {
            Step::Review | Step::Commit => None,
            Step::PullRequest => Some(BranchPart::PullRequest),
            Step::Checks => Some(BranchPart::Checks),
            Step::Merge => Some(BranchPart::Merge),
        }
    }
}

/// What the tab asks of the workspace.
pub enum ChangesEvent {
    /// The diff is being read: write summaries for it.
    Summarize,
    /// The branch or its commits changed.
    Shipped,
    /// Put this in the project agent's prompt box as a chip.
    SendToThread { icon: IconName, label: String, text: String },
}

impl EventEmitter<ChangesEvent> for ChangesView {}

/// What's running, and the keys it leaves working.
#[derive(Clone, Copy, PartialEq)]
enum Busy {
    /// The project's checks, in the terminal shown.
    Checks,
    Work(&'static str),
}

/// What's drawn between the steps and the bar.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Body {
    Files,
    /// The files, with nothing changed: no diff to take the keyboard.
    NoFiles,
    /// The pull request form, filled in.
    Form,
    /// A line saying why there's no form or pull request.
    Text,
    GitHub,
}

/// A file in the list.
struct Row {
    path: String,
    old: Option<String>,
    kind: ChangeKind,
    counts: Option<(usize, usize)>,
    /// Whether it goes in the commit; `None` when files can't be picked.
    picked: Option<bool>,
}

pub struct ChangesView {
    owner: WeakEntity<Workspace>,
    id: String,
    root: PathBuf,
    changes: Entity<ProjectChanges>,
    review: Entity<ReviewView>,
    /// The checked-out branch's pull request.
    github: Entity<GitHubView>,
    step: Step,
    /// Just opened: move to the step the branch has reached once that's known, unless the user
    /// goes somewhere first.
    settling: bool,
    visible: bool,

    /// The [`ProjectChanges::version`] and pull request commit last read for.
    read_for: (u64, Option<String>),
    reading: bool,
    /// Something changed while it was reading or busy.
    reread: bool,
    snapshot: Option<Snapshot>,
    read_error: Option<String>,
    reach: Reach,
    /// Files ticked or unticked by hand. The rest go in the commit unless Git doesn't know them.
    choices: BTreeMap<String, bool>,

    commands: Commands,
    branch: Entity<InputState>,
    message: Entity<TextareaState>,
    passed: bool,
    failed: bool,
    terminal: Option<Entity<TerminalView>>,

    pr_branch: Entity<InputState>,
    pub(super) pr_title: Entity<InputState>,
    pr_body: Entity<TextareaState>,
    /// What TJ filled the form with, so preparing it again keeps what the user wrote.
    filled: [String; 3],
    destination: Option<Destination>,
    /// The last commit made here had passed the project's checks.
    checked: bool,
    /// The commit the form was last prepared for, whether or not that worked.
    prepared: Option<String>,
    /// A model is writing the form's text. Dropped to stop waiting for it.
    drafting: Option<Task<()>>,
    /// The form's description was drafted by a model, from the diff.
    drafted: bool,
    /// Asks the model; tests answer themselves.
    pub(super) ask: pr_draft::Ask,

    busy: Option<Busy>,
    note: String,
    error: Option<String>,
    /// What was drawn last.
    body: Body,
    /// The tab's width at the last paint.
    width: Option<Pixels>,
    scroll: ScrollHandle,
    focus: FocusHandle,
    _terminal_exit: Option<Subscription>,
    _subscriptions: Vec<Subscription>,
}

impl ChangesView {
    pub fn new(
        owner: WeakEntity<Workspace>,
        id: String,
        root: PathBuf,
        review: Entity<ReviewView>,
        github: Entity<GitHubView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let changes = review.read(cx).changes.clone();
        let subscriptions = vec![
            cx.observe_in(&changes, window, |this, _, window, cx| this.follow(window, cx)),
            cx.observe_in(&github, window, |this, _, window, cx| this.follow(window, cx)),
            cx.observe(&review, |_, _, cx| cx.notify()),
        ];
        let input = |placeholder: &'static str, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| InputState::new(window, cx).placeholder(placeholder))
        };
        Self {
            owner,
            id,
            root,
            changes,
            review,
            github,
            step: Step::Review,
            settling: true,
            visible: false,
            read_for: (0, None),
            reading: false,
            reread: false,
            snapshot: None,
            read_error: None,
            reach: Reach::default(),
            choices: BTreeMap::new(),
            commands: Commands::default(),
            branch: input("On this branch, or type a new one", window, cx),
            message: cx.new(|cx| TextareaState::new(window, cx).auto_grow(2, 7).placeholder("Commit message")),
            passed: false,
            failed: false,
            terminal: None,
            pr_branch: input("Branch", window, cx),
            pr_title: input("Title", window, cx),
            pr_body: cx.new(|cx| TextareaState::new(window, cx).auto_grow(6, 18).placeholder("Description")),
            filled: Default::default(),
            destination: None,
            checked: false,
            prepared: None,
            drafting: None,
            drafted: false,
            ask: pr_draft::ask,
            busy: None,
            note: String::new(),
            error: None,
            body: Body::NoFiles,
            width: None,
            scroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
            _terminal_exit: None,
            _subscriptions: subscriptions,
        }
    }

    /// The tab's title, with how many files changed.
    pub fn title(&self, cx: &App) -> String {
        match self.changes.read(cx).changes.files.len() {
            0 => "Changes".into(),
            n => format!("Changes · {n}"),
        }
    }

    #[cfg(test)]
    pub fn step(&self) -> Step {
        self.step
    }

    #[cfg(test)]
    pub fn github(&self) -> &Entity<GitHubView> {
        &self.github
    }

    /// The pull request form's branch, title and description.
    #[cfg(test)]
    pub fn form_text(&self, cx: &App) -> [String; 3] {
        let (branch, title, body) = (self.pr_branch.read(cx), self.pr_title.read(cx), self.pr_body.read(cx));
        [branch.value().to_string(), title.value().to_string(), body.value().to_string()]
    }

    #[cfg(test)]
    pub fn is_drafting(&self) -> bool {
        self.drafting.is_some()
    }

    #[cfg(test)]
    pub fn is_busy(&self) -> bool {
        self.busy.is_some()
    }

    #[cfg(test)]
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// The project's commands were edited.
    pub fn set_commands(&mut self, commands: Commands, cx: &mut Context<Self>) {
        if self.commands != commands {
            self.commands = commands;
            self.passed = false;
            cx.notify();
        }
    }

    /// The tab is being opened: on `step`, or on the one the branch has reached.
    pub fn open(&mut self, step: Option<Step>, window: &mut Window, cx: &mut Context<Self>) {
        self.github.update(cx, |g, cx| g.look_again(true, cx));
        self.settling = step.is_none();
        let step = step.unwrap_or_else(|| self.reached(cx));
        self.enter(step, window, cx);
        self.read(window, cx);
    }

    /// Keep git and GitHub read only while the tab is on screen in a focused window.
    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.visible != visible {
            self.visible = visible;
            self.github.update(cx, |g, cx| g.set_visible(visible, cx));
            // The next render reads what changed meanwhile.
            self.reread |= visible;
            cx.notify();
        }
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    fn body(&self, cx: &App) -> Body {
        if self.step < Step::PullRequest {
            let empty = self.changes.read(cx).shown().next().is_none();
            return if empty { Body::NoFiles } else { Body::Files };
        }
        match self.github.read(cx).branch_pr() {
            BranchPr::Missing if self.shows_merged(cx) => Body::GitHub,
            BranchPr::Missing if self.step == Step::PullRequest && self.destination.is_some() => Body::Form,
            BranchPr::Missing => Body::Text,
            BranchPr::Found(_) | BranchPr::Looking | BranchPr::Off => Body::GitHub,
        }
    }

    /// Put the keyboard where the step starts.
    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        match self.body(cx) {
            _ if self.step == Step::Commit => self.message.update(cx, |m, cx| m.focus(window, cx)),
            Body::Files => self.review.update(cx, |r, cx| r.focus(window, cx)),
            Body::Form => self.pr_title.update(cx, |t, cx| t.focus(window, cx)),
            Body::GitHub => {
                let handle = self.github.read(cx).focus_handle(cx);
                window.focus(&handle, cx);
            }
            Body::NoFiles | Body::Text => window.focus(&self.focus, cx),
        }
    }

    // ---------- steps ----------

    /// The merged pull request stays up after merging, though the project may be back on the base
    /// branch by then.
    fn shows_merged(&self, cx: &App) -> bool {
        self.step == Step::Merge && self.github.read(cx).just_merged()
    }

    fn dirty(&self, cx: &App) -> bool {
        match &self.snapshot {
            Some(snapshot) => !snapshot.entries.is_empty(),
            None => !self.changes.read(cx).changes.files.is_empty(),
        }
    }

    /// The step the branch has reached, as far as it's known.
    fn reached(&self, cx: &App) -> Step {
        if self.dirty(cx) {
            return Step::Review;
        }
        match self.github.read(cx).branch_pr() {
            BranchPr::Found(pr) => match pr.state {
                PrState::Merged => Step::Merge,
                PrState::Draft | PrState::Closed => Step::PullRequest,
                PrState::Open if self.reach.unpushed > 0 => Step::PullRequest,
                PrState::Open => match pr.checks_state() {
                    ChecksState::Pending | ChecksState::Failing => Step::Checks,
                    ChecksState::Passing | ChecksState::None => Step::Merge,
                },
            },
            _ if self.reach.ahead > 0 => Step::PullRequest,
            _ => Step::Review,
        }
    }

    /// Something the steps show changed.
    fn follow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.visible || self.settling {
            let now = (self.changes.read(cx).version, self.github.read(cx).pushed_sha());
            if self.read_for != now {
                self.read(window, cx);
            }
        }
        self.settle(window, cx);
        self.prepare_if_needed(window, cx);
        cx.notify();
    }

    fn settle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // What was read before the tab opened may be out of date.
        let unread = self.snapshot.is_none() && self.read_error.is_none();
        // How much isn't pushed depends on the commit the pull request turns out to be at.
        let moved = self.read_for.1 != self.github.read(cx).pushed_sha();
        if !self.settling || self.reading || self.reread || unread || moved {
            return;
        }
        let step = self.reached(cx);
        if self.dirty(cx) || !self.github.read(cx).looking() {
            self.settling = false;
        }
        if step != self.step {
            self.enter(step, window, cx);
        }
    }

    /// The user goes to `step`.
    fn go(&mut self, step: Step, window: &mut Window, cx: &mut Context<Self>) {
        self.settling = false;
        self.enter(step, window, cx);
        self.focus(window, cx);
    }

    fn enter(&mut self, step: Step, window: &mut Window, cx: &mut Context<Self>) {
        if self.step != step {
            self.step = step;
            self.error = None;
            if !matches!(self.busy, Some(Busy::Checks)) {
                self.note.clear();
            }
        }
        if let Some(part) = step.part() {
            self.github.update(cx, |g, cx| g.show_part(part, cx));
        }
        if step == Step::Review {
            cx.emit(ChangesEvent::Summarize);
        }
        // The workspace may be the one opening this, and can't be read until it's done.
        cx.defer_in(window, |this, window, cx| {
            this.load_commands(cx);
            this.prepare_if_needed(window, cx);
        });
        cx.notify();
    }

    fn step_by(&mut self, by: isize, window: &mut Window, cx: &mut Context<Self>) {
        let at = self.step as isize + by;
        if let Some(step) = usize::try_from(at).ok().and_then(|at| Step::ALL.get(at)) {
            self.go(*step, window, cx);
        }
    }

    // ---------- reading git ----------

    fn load_commands(&mut self, cx: &mut Context<Self>) {
        if let Some(commands) = self.owner.upgrade().map(|w| w.read(cx).commands(&self.id)) {
            self.set_commands(commands, cx);
        }
    }

    /// Read the uncommitted files and how far the branch is, in the background. Not while
    /// something runs: checks and the commit are held to the files as they were when they started.
    fn read(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.reading || self.busy.is_some() {
            self.reread = true;
            return;
        }
        self.reading = true;
        self.read_for = (self.changes.read(cx).version, self.github.read(cx).pushed_sha());
        let (root, pushed) = (self.root.clone(), self.read_for.1.clone());
        cx.spawn_in(window, async move |this, cx| {
            let (snapshot, reach) = cx
                .background_executor()
                .spawn(async move { (Snapshot::read(&root), Reach::read(&root, pushed.as_deref())) })
                .await;
            let _ = this.update_in(cx, |v: &mut Self, window, cx| {
                v.reading = false;
                if v.busy.is_some() {
                    v.reread = true;
                    return;
                }
                if v.reach.head != reach.head {
                    v.github.update(cx, |g, cx| g.look_again(false, cx));
                }
                v.reach = reach;
                match snapshot {
                    Ok(snapshot) => v.take_snapshot(snapshot, cx),
                    Err(err) => {
                        v.snapshot = None;
                        v.passed = false;
                        v.read_error = Some(format!("{err:#}"));
                    }
                }
                v.settle(window, cx);
                v.prepare_if_needed(window, cx);
                v.read_again(window, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn read_again(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.reread) {
            self.read(window, cx);
        }
    }

    fn take_snapshot(&mut self, new: Snapshot, cx: &mut Context<Self>) {
        self.read_error = None;
        let before = self.snapshot.take();
        if let Some(before) = before.filter(|before| *before != new) {
            if self.passed {
                self.passed = false;
                self.note = "Files changed since the checks ran. Look at them, then run the checks again.".into();
            }
            // A file that turns up while the message is being written isn't what it describes.
            if !self.message.read(cx).value().trim().is_empty() {
                let known: HashSet<&str> = before.entries.iter().map(|e| e.path.as_str()).collect();
                for entry in new.entries.iter().filter(|e| !known.contains(e.path.as_str())) {
                    self.choices.entry(entry.path.clone()).or_insert(false);
                }
            }
        }
        let shown = self.changes.read(cx).focus.clone();
        if shown.is_some_and(|path| !new.entries.iter().any(|e| e.path == path)) {
            self.changes.update(cx, |c, cx| c.set_focus(None, cx));
        }
        self.snapshot = Some(new);
    }

    fn picked(&self, entry: &Entry) -> bool {
        self.choices.get(&entry.path).copied().unwrap_or(entry.status != "??")
    }

    /// The indexes of the files that go in the commit.
    fn selection(&self) -> Vec<usize> {
        let entries = self.snapshot.iter().flat_map(|s| s.entries.iter());
        entries.enumerate().filter(|(_, e)| self.picked(e)).map(|(ix, _)| ix).collect()
    }

    /// The files listed: the ones Git can commit, or before those are read (or when they can't
    /// be), the ones in the diff.
    fn rows(&self, cx: &App) -> Vec<Row> {
        let files = &self.changes.read(cx).changes.files;
        let Some(snapshot) = &self.snapshot else {
            let row = |f: &changes::FileChange| Row {
                path: f.path.clone(),
                old: None,
                kind: f.kind,
                counts: Some((f.additions, f.deletions)),
                picked: None,
            };
            return files.iter().map(row).collect();
        };
        let row = |entry: &Entry| {
            let file = files.iter().find(|f| f.path == entry.path);
            Row {
                path: entry.path.clone(),
                old: entry.old.clone(),
                kind: file.map_or_else(|| status_kind(&entry.status), |f| f.kind),
                counts: file.map(|f| (f.additions, f.deletions)),
                picked: Some(self.picked(entry)),
            }
        };
        snapshot.entries.iter().map(row).collect()
    }

    /// Show the file `by` places down the list from the one shown; before the first is all of them.
    fn move_by(&mut self, by: isize, cx: &mut Context<Self>) {
        let rows = self.rows(cx);
        let focus = self.changes.read(cx).focus.clone();
        let at = focus.and_then(|path| rows.iter().position(|r| r.path == path)).map_or(0, |ix| ix + 1);
        let to = at.saturating_add_signed(by).min(rows.len());
        if to != at {
            self.show_file(to.checked_sub(1).map(|ix| rows[ix].path.clone()), cx);
            self.scroll.scroll_to_item(to);
        }
    }

    fn show_file(&mut self, path: Option<String>, cx: &mut Context<Self>) {
        self.settling = false;
        self.changes.update(cx, |c, cx| c.set_focus(path, cx));
        cx.notify();
    }

    /// Tick or untick a file, or with `None` all of them.
    fn toggle(&mut self, path: Option<String>, cx: &mut Context<Self>) {
        let Some(snapshot) = self.snapshot.as_ref().filter(|_| self.busy.is_none()) else { return };
        self.settling = false;
        let on = match &path {
            Some(path) => snapshot.entries.iter().find(|e| e.path == *path).is_some_and(|e| !self.picked(e)),
            None => snapshot.entries.iter().any(|e| !self.picked(e)),
        };
        let paths = snapshot.entries.iter().map(|e| &e.path).filter(|p| path.as_ref().is_none_or(|path| path == *p));
        let chosen: Vec<_> = paths.map(|p| (p.clone(), on)).collect();
        self.choices.extend(chosen);
        cx.notify();
    }

    // ---------- work ----------

    fn task<T: Send + 'static>(
        &mut self,
        label: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
        run: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
        done: impl FnOnce(&mut Self, T, &mut Window, &mut Context<Self>) + 'static,
    ) {
        if self.busy.is_some() {
            return;
        }
        self.error = None;
        self.busy = Some(Busy::Work(label));
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx.background_executor().spawn(async move { run() }).await;
            let _ = this.update_in(cx, |v: &mut Self, window, cx| {
                v.busy = None;
                match result {
                    Ok(value) => done(v, value, window, cx),
                    Err(err) => {
                        v.error = Some(format!("{err:#}"));
                        // The files or the branch may not be what was listed any more.
                        v.reread = true;
                    }
                }
                v.read_again(window, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(snapshot) = self.snapshot.clone() else { return };
        let paths: BTreeSet<_> = self.selection().into_iter().map(|ix| snapshot.entries[ix].path.clone()).collect();
        let Some(owner) = self.owner.upgrade().filter(|_| !paths.is_empty()) else { return };
        let Some((target, overview)) = owner.read(cx).drafting_helper(helper::Job::Commit, cx) else {
            self.error = Some("No helper model may write commit messages for this account.".into());
            cx.notify();
            return;
        };
        let mut input = format!(
            "Goal: {}\nCurrent work: {}\n",
            overview.goal.as_deref().unwrap_or(""),
            overview.now.as_deref().unwrap_or("")
        );
        for path in &paths {
            input.push_str(&format!("Selected: {path}\n"));
        }
        let model = self.changes.read(cx);
        for file in model.changes.files.iter().filter(|f| paths.contains(&f.path)) {
            if let Some(summary) = model.summary(file) {
                input.push_str(&format!("{}: {summary}\n", file.path));
            }
        }
        let root = self.root.clone();
        let original = self.message.read(cx).value().to_string();
        self.task(
            "Drafting a subject…",
            window,
            cx,
            move || {
                let changes = changes::collect(&root)?;
                let files: Vec<_> = changes.files.iter().filter(|f| paths.contains(&f.path)).collect();
                anyhow::ensure!(Snapshot::read(&root)? == snapshot, "Files changed while drafting. Try again.");
                input.push_str(&changes::summary_prompt(&[], &files));
                changes::draft_message(&target, &root, &input)
            },
            move |v, text, window, cx| {
                if v.message.read(cx).value() != original {
                    v.note = format!("Suggested subject · {text}");
                    return;
                }
                let rest = original.split_once('\n').map(|(_, r)| format!("\n{r}")).unwrap_or_default();
                v.message.update(cx, |i, cx| i.set_value(format!("{text}{rest}"), window, cx));
            },
        );
    }

    fn run_checks(&mut self, script: String, window: &mut Window, cx: &mut Context<Self>) {
        self.error = None;
        self.note.clear();
        self.passed = false;
        self.failed = false;
        match TerminalView::spawn_command(Some(self.root.clone()), delivery::shell(script), window, cx) {
            Err(e) => self.error = Some(format!("{e:#}")),
            Ok(term) => {
                self.busy = Some(Busy::Checks);
                self._terminal_exit = Some(cx.subscribe_in(&term, window, |v, t, _: &TerminalExited, window, cx| {
                    v.busy = None;
                    v.passed = t.read(cx).exit_status().is_some_and(|s| s.success());
                    if v.passed {
                        v.note = "Checks passed. Review the selection before committing.".into();
                    } else {
                        v.failed = true;
                        v.error = Some("Checks failed. No commit was made.".into());
                    }
                    // Checks may format files: then what passed isn't what was listed.
                    v.read(window, cx);
                    cx.notify();
                }));
                self.terminal = Some(term);
            }
        }
        cx.notify();
    }

    fn commit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let selected = self.selection();
        let Some(snapshot) = self.snapshot.clone().filter(|_| !selected.is_empty()) else { return };
        if !self.passed
            && let Some(script) = self.commands.script(Job::Checks)
        {
            self.run_checks(script, window, cx);
            return;
        }
        let message = self.message.read(cx).value().to_string();
        let branch = self.branch.read(cx).value().trim().to_owned();
        let root = self.root.clone();
        self.task(
            "Committing…",
            window,
            cx,
            move || snapshot.commit(&root, &selected, &message, &branch),
            |v, sha, window, cx| {
                v.checked = std::mem::take(&mut v.passed);
                v.terminal = None;
                v.choices.clear();
                v.message.update(cx, |i, cx| i.set_value("", window, cx));
                v.branch.update(cx, |i, cx| i.set_value("", window, cx));
                v.changes.update(cx, |c, cx| c.refresh(cx));
                v.reread = true;
                cx.emit(ChangesEvent::Shipped);
                if !matches!(v.github.read(cx).branch_pr(), BranchPr::Off) {
                    v.github.update(cx, |g, cx| g.look_again(true, cx));
                    v.go(Step::PullRequest, window, cx);
                }
                v.note = format!("Committed {sha} locally.");
            },
        );
    }

    /// Whether there's nothing on the branch to publish.
    fn nothing_to_publish(&self) -> bool {
        self.reach.head.as_ref().is_none_or(|h| h.sha.is_empty())
            || (self.reach.base.is_some() && self.reach.ahead == 0)
    }

    /// Fill in the pull request form when its step is up, there's no pull request, and it wasn't
    /// filled in for this commit yet.
    fn prepare_if_needed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let sha = self.reach.head.as_ref().map(|h| h.sha.clone());
        if self.step == Step::PullRequest
            && self.busy.is_none()
            && !self.nothing_to_publish()
            && self.prepared != sha
            && matches!(self.github.read(cx).branch_pr(), BranchPr::Missing)
        {
            self.prepare(window, cx);
        }
    }

    fn prepare(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(owner) = self.owner.upgrade() else { return };
        self.prepared = self.reach.head.as_ref().map(|h| h.sha.clone());
        self.destination = None;
        self.drafting = None;
        let workspace = owner.read(cx);
        let login = workspace.state.project(&self.id).and_then(|p| p.github_account.clone());
        let overview = workspace.active_thread().map(|t| t.read(cx).overview.clone()).unwrap_or_default();
        let root = self.root.clone();
        let note = std::mem::take(&mut self.note);
        self.task(
            "Checking the GitHub account…",
            window,
            cx,
            move || Ok((Destination::load(&root, login)?, delivery::last_subject(&root)?)),
            move |v, (dest, title), window, cx| v.show_form(dest, title, &overview, window, cx),
        );
        self.note = note;
    }

    /// Fill the form from the last commit and the thread's overview, then have it drafted from the
    /// diff, if a helper model may.
    pub(super) fn show_form(
        &mut self,
        dest: Destination,
        title: String,
        overview: &crate::overview::Overview,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let branch =
            if dest.base == dest.head.branch { delivery::branch_name(&title) } else { dest.head.branch.clone() };
        self.drafted &= self.fill([branch, title, describe(overview, self.checked)], window, cx).contains(&DESCRIPTION);
        self.prepared = Some(dest.head.sha.clone());
        self.destination = Some(dest);
        // The workspace may be the one showing this, and can't be read until it's done.
        cx.defer_in(window, |v, window, cx| v.draft_form(false, window, cx));
    }

    /// The branch the form's commit is on: a new one already, when only creating the pull request
    /// failed.
    fn on_branch(&self, dest: &Destination) -> String {
        let now = self.reach.head.as_ref().filter(|head| head.sha == dest.head.sha);
        now.unwrap_or(&dest.head).branch.clone()
    }

    /// Have a model write the form's text from everything the branch would publish. What the user
    /// wrote, also meanwhile, stays. `asked` is whether they asked for it, and so want to know why
    /// it can't be done.
    fn draft_form(&mut self, asked: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dest) = self.destination.clone().filter(|_| self.busy.is_none()) else { return };
        let Some(owner) = self.owner.upgrade() else { return };
        let workspace = owner.read(cx);
        let Some((target, overview)) = workspace.drafting_helper(helper::Job::PullRequest, cx) else {
            if asked {
                self.error = Some("No helper model may write pull requests for this account.".into());
                cx.notify();
            }
            return;
        };
        let brief = Brief {
            head: dest.head.clone(),
            base: format!("refs/remotes/{}/{}", dest.remote.name, dest.base),
            overview,
            requests: workspace.active_thread().map(|t| t.read(cx).recent_requests(5)).unwrap_or_default(),
            checked: self.checked,
            guidance: cx.try_global::<crate::settings::Settings>().and_then(|s| s.pull_request_style.clone()),
        };
        let (root, ask) = (self.root.clone(), self.ask);
        self.error = None;
        if asked {
            self.note.clear();
        }
        self.drafting = Some(cx.spawn_in(window, async move |this, cx| {
            let draft = cx.background_executor().spawn(async move { brief.draft(&target, &root, ask) }).await;
            let _ = this.update_in(cx, |v: &mut Self, window, cx| {
                v.drafting = None;
                match draft {
                    // The text there already will do.
                    Err(err) => v.note = format!("Couldn't draft it from the diff: {err:#}"),
                    Ok(draft) => {
                        // A branch that has a name keeps it.
                        let on = v.on_branch(&dest);
                        let branch = if on == dest.base { draft.branch } else { on };
                        let kept = v.fill([branch, draft.title, draft.body], window, cx);
                        v.drafted |= !kept.contains(&DESCRIPTION);
                        if !kept.is_empty() {
                            v.note = format!(
                                "Kept your {}. Clear it and press Alt+D to have it drafted.",
                                kept.join(" and ")
                            );
                        }
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Alt+D on the form: draft it again, or stop waiting for a draft.
    pub(super) fn toggle_drafting(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.drafting.take().is_some() {
            self.note = "Stopped drafting.".into();
            cx.notify();
        } else {
            self.draft_form(true, window, cx);
        }
    }

    /// Put these in the form, leaving what the user wrote themselves. Gives the fields left.
    fn fill(
        &mut self,
        [branch, title, body]: [String; 3],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<&'static str> {
        let stale = |now: &str, filled: &str| now.trim().is_empty() || now == filled;
        let mut kept = Vec::new();
        if stale(&self.pr_branch.read(cx).value(), &self.filled[0]) {
            self.pr_branch.update(cx, |i, cx| i.set_value(branch.clone(), window, cx));
        } else {
            kept.push("branch name");
        }
        if stale(&self.pr_title.read(cx).value(), &self.filled[1]) {
            self.pr_title.update(cx, |i, cx| i.set_value(title.clone(), window, cx));
        } else {
            kept.push("title");
        }
        if stale(&self.pr_body.read(cx).value(), &self.filled[2]) {
            self.pr_body.update(cx, |i, cx| i.set_value(body.clone(), window, cx));
        } else {
            kept.push(DESCRIPTION);
        }
        self.filled = [branch, title, body];
        kept
    }

    fn publish(&mut self, dest: Destination, window: &mut Window, cx: &mut Context<Self>) {
        let branch = self.pr_branch.read(cx).value().trim().to_owned();
        let title = self.pr_title.read(cx).value().to_string();
        let body = self.pr_body.read(cx).value().to_string();
        let root = self.root.clone();
        self.task(
            "Pushing and creating the pull request…",
            window,
            cx,
            move || dest.publish(&root, &branch, &title, &body),
            |v, number, window, cx| {
                v.destination = None;
                v.prepared = None;
                v.filled = Default::default();
                for input in [&v.pr_branch, &v.pr_title] {
                    input.update(cx, |i, cx| i.set_value("", window, cx));
                }
                v.pr_body.update(cx, |i, cx| i.set_value("", window, cx));
                v.github.update(cx, |g, cx| g.show_created(number, cx));
                v.reread = true;
                cx.emit(ChangesEvent::Shipped);
                v.go(Step::Checks, window, cx);
                v.note = format!("Created pull request #{number}.");
            },
        );
    }

    /// Alt+A: the failed checks go to the agent, the project's own on the Commit step or GitHub's
    /// on the Checks step.
    fn send_failure(&mut self, cx: &mut Context<Self>) {
        let (icon, label, text) = match self.step {
            Step::Commit if self.checks_failed() => {
                let Some(term) = &self.terminal else { return };
                let text = crate::terminal::agent_quote(&term.read(cx).job_output(), Some(&self.root)).1;
                (IconName::SquareTerminal, "Failed checks".to_string(), text)
            }
            Step::Checks => {
                let BranchPr::Found(pr) = self.github.read(cx).branch_pr() else { return };
                let Some((label, text)) = fix_prompt::failed_checks(pr, Some(&pr.head)) else { return };
                (IconName::Wrench, label, text)
            }
            _ => return,
        };
        cx.emit(ChangesEvent::SendToThread { icon, label, text });
    }

    fn checks_failed(&self) -> bool {
        self.failed && self.terminal.is_some() && self.busy.is_none()
    }

    /// Alt+Enter: what the step's main button does.
    pub(super) fn primary(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        match self.step {
            Step::Review => {
                if self.dirty(cx) {
                    self.go(Step::Commit, window, cx);
                }
            }
            Step::Commit => {
                self.load_commands(cx);
                self.commit(window, cx);
            }
            Step::PullRequest => match self.github.read(cx).branch_pr() {
                BranchPr::Found(_) if self.reach.unpushed > 0 => {
                    self.github.update(cx, |g, cx| g.push_branch(cx));
                }
                BranchPr::Found(_) => self.go(Step::Checks, window, cx),
                // Its text is about to change.
                BranchPr::Missing if self.drafting.is_some() => {}
                BranchPr::Missing if !self.nothing_to_publish() => match self.destination.clone() {
                    Some(dest) => self.publish(dest, window, cx),
                    None => self.prepare(window, cx),
                },
                _ => {}
            },
            Step::Checks => {
                if matches!(self.github.read(cx).branch_pr(), BranchPr::Found(_)) {
                    self.go(Step::Merge, window, cx);
                }
            }
            Step::Merge => {
                if matches!(self.github.read(cx).branch_pr(), BranchPr::Found(_)) {
                    // Merging would leave out what isn't pushed.
                    let push = self.reach.unpushed > 0;
                    self.github.update(cx, |g, cx| if push { g.push_branch(cx) } else { g.merge_now(cx) });
                }
            }
        }
    }

    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let k = &event.keystroke;
        if self.busy == Some(Busy::Checks)
            && k.modifiers.control
            && !k.modifiers.alt
            && k.key == "c"
            && let Some(term) = &self.terminal
        {
            term.read(cx).type_text("\x03");
            cx.stop_propagation();
            return;
        }
        if !k.modifiers.alt || k.modifiers.control || k.modifiers.shift || k.modifiers.platform {
            return;
        }
        let key = k.key.as_str();
        // A held shortcut must never advance through checks, commit and publication.
        if event.is_held && !matches!(key, "up" | "down") {
            cx.stop_propagation();
            return;
        }
        let files = matches!(self.step, Step::Review | Step::Commit);
        let form = self.step == Step::PullRequest && self.destination.is_some();
        match key {
            "left" => self.step_by(-1, window, cx),
            "right" => self.step_by(1, window, cx),
            "enter" => self.primary(window, cx),
            "up" if files => self.move_by(-1, cx),
            "down" if files => self.move_by(1, cx),
            "space" if files => self.toggle(self.changes.read(cx).focus.clone(), cx),
            "r" if files => {
                self.changes.update(cx, |c, cx| c.refresh(cx));
                self.read(window, cx);
            }
            "a" if matches!(self.step, Step::Commit | Step::Checks) => self.send_failure(cx),
            "d" if self.step == Step::Commit => self.draft(window, cx),
            "1" if self.step == Step::Commit => self.branch.update(cx, |i, cx| i.focus(window, cx)),
            "3" if self.step == Step::Commit => self.message.update(cx, |i, cx| i.focus(window, cx)),
            "d" if form => self.toggle_drafting(window, cx),
            "1" if form => self.pr_branch.update(cx, |i, cx| i.focus(window, cx)),
            "2" if form => self.pr_title.update(cx, |i, cx| i.focus(window, cx)),
            "3" if form => self.pr_body.update(cx, |i, cx| i.focus(window, cx)),
            _ => return,
        }
        cx.stop_propagation();
    }
}

fn commits(n: usize) -> String {
    if n == 1 { "1 commit".into() } else { format!("{n} commits") }
}

/// The pull request description to start from: what the thread was for and what it did.
fn describe(overview: &crate::overview::Overview, checked: bool) -> String {
    let mut body = Vec::new();
    if let Some(goal) = &overview.goal {
        body.push(format!("## Goal\n\n{goal}"));
    }
    if let Some(now) = &overview.now {
        body.push(format!("## Changes\n\n{now}"));
    }
    let done: Vec<_> = overview.tasks.iter().filter(|t| t.done).map(|t| format!("- {}", t.text)).collect();
    if !done.is_empty() {
        body.push(done.join("\n"));
    }
    if checked {
        body.push("## Checks\n\nProject checks passed locally.".into());
    }
    body.join("\n\n")
}

/// What a `git status` code says happened to a file that isn't in the diff.
fn status_kind(status: &str) -> ChangeKind {
    if status == "??" || status.contains('A') {
        ChangeKind::Added
    } else if status.contains('D') {
        ChangeKind::Deleted
    } else if status.contains('R') {
        ChangeKind::Renamed
    } else {
        ChangeKind::Modified
    }
}

impl ChangesView {
    fn render_steps(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (fg, muted, border, accent) = (theme.foreground, theme.muted_foreground, theme.border, theme.primary);
        let (green, red, yellow) = (theme.success, theme.danger, theme.warning);
        let pr = match self.github.read(cx).branch_pr() {
            BranchPr::Found(pr) => Some(pr),
            _ => None,
        };
        let merged = pr.is_some_and(|pr| pr.state == PrState::Merged) || self.shows_merged(cx);
        let committed = !self.dirty(cx) && (self.reach.ahead > 0 || pr.is_some());
        let steps = Step::ALL.into_iter().enumerate().map(|(ix, step)| {
            let on = self.step == step;
            let done = (IconName::Check, green);
            let (label, mark) = match step {
                Step::Review => ("Review".to_string(), committed.then_some(done)),
                Step::Commit => ("Commit".to_string(), committed.then_some(done)),
                Step::PullRequest => match pr {
                    Some(pr) if self.reach.unpushed > 0 => {
                        (format!("Pull request #{}", pr.number), Some((IconName::ArrowUpFromLine, yellow)))
                    }
                    Some(pr) => (format!("Pull request #{}", pr.number), Some(done)),
                    None => ("Pull request".to_string(), None),
                },
                Step::Checks => {
                    let mark = match pr.map(|pr| pr.checks_state()) {
                        Some(ChecksState::Passing) => Some(done),
                        Some(ChecksState::Failing) => Some((IconName::X, red)),
                        Some(ChecksState::Pending) => Some((IconName::LoaderCircle, yellow)),
                        Some(ChecksState::None) | None => None,
                    };
                    ("Checks".to_string(), mark)
                }
                Step::Merge => ("Merge".to_string(), merged.then_some(done)),
            };
            h_flex().flex_none().gap_2().when(ix > 0, |el| el.child(div().w_4().h(px(1.)).bg(border))).child(
                h_flex()
                    .id(step.id())
                    .test_support()
                    .gap_1p5()
                    .px_1()
                    .py_2()
                    .cursor_pointer()
                    .border_b_2()
                    .map(|el| {
                        if on {
                            el.border_color(accent).text_color(fg).font_weight(FontWeight::MEDIUM)
                        } else {
                            el.border_color(transparent_black()).text_color(muted).hover(|el| el.text_color(fg))
                        }
                    })
                    .children(mark.map(|(icon, color)| Icon::new(icon).xsmall().text_color(color)))
                    .child(label)
                    .on_click(cx.listener(move |v, _, window, cx| v.go(step, window, cx))),
            )
        });
        h_flex()
            .id("changes-steps")
            .flex_none()
            .w_full()
            .overflow_x_scroll()
            .px_3()
            .gap_2()
            .text_sm()
            .border_b_1()
            .border_color(border)
            .children(steps)
            .child(div().flex_1())
            .child(div().flex_none().text_xs().text_color(muted).child("Alt+←/→"))
    }

    fn render_files(&self, narrow: bool, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let rows = self.rows(cx);
        let touched = self.owner.upgrade().and_then(|w| w.read(cx).active_thread()).map(|thread| {
            let thread = thread.read(cx);
            changes::touched_relative(&self.root, &thread.touched)
        });
        let touched = touched.unwrap_or_default();
        let model = self.changes.read(cx);
        let focus = model.focus.clone();
        let (additions, deletions) = (model.changes.additions(), model.changes.deletions());
        let theme = cx.theme();
        let (muted, accent, hover, border) = (theme.muted_foreground, theme.primary, theme.list_hover, theme.border);
        let (added, deleted, modified) = (theme.success, theme.danger, theme.warning);
        let mono = theme.mono_font_family.clone();
        let counts = |adds: usize, dels: usize| {
            h_flex()
                .flex_none()
                .gap_1()
                .text_xs()
                .font_family(mono.clone())
                .child(div().text_color(added).child(format!("+{adds}")))
                .child(div().text_color(deleted).child(format!("−{dels}")))
        };
        let tick = |id: SharedString, on: bool, path: Option<String>, cx: &mut Context<Self>| {
            let icon = if on { IconName::SquareCheck } else { IconName::Square };
            div()
                .id(id)
                .test_support()
                .flex_none()
                .text_color(if on { accent } else { muted })
                .child(Icon::new(icon).small())
                .on_click(cx.listener(move |v, _, _, cx| {
                    cx.stop_propagation();
                    v.toggle(path.clone(), cx);
                }))
        };
        let row = |id: SharedString, on: bool| {
            h_flex()
                .id(id)
                .test_support()
                .flex_none()
                .w_full()
                .gap_2()
                .px_3()
                .py_1()
                .cursor_pointer()
                .map(|el| if on { el.bg(accent.opacity(0.12)) } else { el.hover(|el| el.bg(hover)) })
        };
        let picked = rows.iter().filter(|r| r.picked == Some(true)).count();
        let all = (!rows.is_empty()).then(|| {
            let label = match self.snapshot {
                Some(_) => format!("All files · {picked} of {} ticked", rows.len()),
                None => format!("All files · {}", rows.len()),
            };
            row("changes-all".into(), focus.is_none())
                .when(self.snapshot.is_some(), |el| {
                    el.child(tick("changes-tick-all".into(), picked == rows.len(), None, cx))
                })
                .child(div().flex_1().min_w_0().truncate().child(label))
                .child(counts(additions, deletions))
                .on_click(cx.listener(|v, _, _, cx| v.show_file(None, cx)))
        });
        let files = rows.iter().enumerate().map(|(ix, file)| {
            let (dir, name) = match file.path.rsplit_once('/') {
                Some((dir, name)) => (format!("{dir}/"), name.to_string()),
                None => (String::new(), file.path.clone()),
            };
            let color = match file.kind {
                ChangeKind::Added => added,
                ChangeKind::Deleted => deleted,
                ChangeKind::Modified => modified,
                ChangeKind::Renamed => accent,
            };
            let path = file.path.clone();
            row(SharedString::from(format!("change-{ix}")), focus.as_ref() == Some(&file.path))
                .when_some(file.picked, |el, on| {
                    el.child(tick(SharedString::from(format!("change-tick-{ix}")), on, Some(path.clone()), cx))
                })
                .child(
                    div()
                        .flex_none()
                        .w_3()
                        .text_xs()
                        .font_family(mono.clone())
                        .text_color(color)
                        .child(file.kind.letter()),
                )
                // The name stays whole; the folder is what gives way.
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_1p5()
                        .child(div().flex_none().max_w_full().truncate().child(name))
                        .child(div().flex_1().min_w_0().truncate().text_xs().text_color(muted).child(
                            match &file.old {
                                Some(old) => format!("was {old}"),
                                None => dir,
                            },
                        )),
                )
                .when(touched.contains(&file.path), |el| {
                    el.child(div().flex_none().size_1p5().rounded_full().bg(accent))
                })
                .children(file.counts.map(|(adds, dels)| counts(adds, dels)))
                .on_click(cx.listener(move |v, _, _, cx| v.show_file(Some(path.clone()), cx)))
        });
        v_flex()
            .id("changes-files")
            .test_support()
            .flex_none()
            .border_color(border)
            .map(|el| {
                if narrow {
                    el.w_full().max_h(relative(0.35)).border_b_1()
                } else {
                    el.w(px(LIST_WIDTH)).h_full().border_r_1()
                }
            })
            .py_1()
            .text_sm()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .children(all)
            .children(files)
            .when(rows.is_empty(), |el| {
                el.child(div().px_3().py_1().text_color(muted).child("No uncommitted changes."))
            })
    }

    /// Under the list: what the step does, and its one main button.
    fn render_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (muted, accent, danger, border) = (theme.muted_foreground, theme.primary, theme.danger, theme.border);
        let busy = self.busy.is_some();
        let hint = |text: &str| div().text_xs().text_color(muted).child(text.to_string());
        let primary = |label: String, disabled: bool, cx: &mut Context<Self>| {
            Button::new("changes-primary")
                .small()
                .primary()
                .disabled(disabled)
                .label(format!("{label} · Alt+Enter"))
                .on_click(cx.listener(|v, _, window, cx| v.primary(window, cx)))
        };
        let status = match self.busy {
            Some(Busy::Checks) => Some(hint("Running checks… Ctrl+C interrupts")),
            Some(Busy::Work(label)) => Some(hint(label)),
            None => None,
        }
        .or_else(|| self.github.read(cx).busy().filter(|_| self.step.part().is_some()).map(hint))
        .or_else(|| (!self.note.is_empty()).then(|| div().text_sm().text_color(accent).child(self.note.clone())));
        let error = self.error.clone().or_else(|| match self.step {
            Step::Commit | Step::PullRequest => self.read_error.clone(),
            _ => None,
        });
        let selected = self.selection().len();
        let line = |left: AnyElement, buttons: Vec<Button>| {
            h_flex().gap_2().child(div().flex_1().min_w_0().child(left)).children(buttons)
        };
        let status_or = |text: &str| match status {
            Some(status) => status.into_any_element(),
            None => hint(text).into_any_element(),
        };
        let content = match self.step {
            Step::Review => line(
                status_or("Alt+↑/↓ goes through the files · Alt+Space ticks one for the commit"),
                vec![primary("Commit".into(), busy || !self.dirty(cx), cx)],
            )
            .into_any_element(),
            Step::Commit => {
                let checks = self.commands.script(Job::Checks).is_some();
                let action = match (checks && !self.passed, selected) {
                    (true, _) => "Run checks".to_string(),
                    (false, 1) => "Commit 1 file".to_string(),
                    (false, n) => format!("Commit {n} files"),
                };
                let on = self.reach.head.as_ref().map_or_else(String::new, |h| format!(" · On {}", h.branch));
                let help = if checks {
                    "Includes every edit in each ticked file, staged or not"
                } else {
                    "Includes every edit in each ticked file, staged or not · No checks configured"
                };
                let mut buttons = Vec::new();
                if self.checks_failed() {
                    buttons.push(
                        Button::new("send-failure")
                            .small()
                            .outline()
                            .label("Send to thread · Alt+A")
                            .on_click(cx.listener(|v, _, _, cx| v.send_failure(cx))),
                    );
                }
                buttons.push(
                    Button::new("generate-subject")
                        .small()
                        .outline()
                        .disabled(busy || selected == 0)
                        .label("Draft · Alt+D")
                        .tooltip("Write a subject for the ticked files")
                        .on_click(cx.listener(|v, _, window, cx| v.draft(window, cx))),
                );
                buttons.push(primary(action, busy || selected == 0, cx));
                v_flex()
                    .gap_2()
                    .child(
                        h_flex()
                            .items_start()
                            .gap_2()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_1()
                                    .child(hint("Message · Alt+3"))
                                    .child(Textarea::new(&self.message)),
                            )
                            .child(
                                v_flex()
                                    .w(px(260.))
                                    .min_w(px(140.))
                                    .gap_1()
                                    .child(div().truncate().child(hint(&format!("New branch · Alt+1{on}"))))
                                    .child(Input::new(&self.branch).disabled(busy)),
                            ),
                    )
                    .child(line(status_or(help), buttons))
                    .into_any_element()
            }
            Step::PullRequest => {
                let (help, action) = match self.github.read(cx).branch_pr() {
                    BranchPr::Found(pr) => match self.reach.unpushed {
                        0 => (String::new(), Some(("Checks".to_string(), false))),
                        n => {
                            let commits = commits(n);
                            let open = matches!(pr.state, PrState::Open | PrState::Draft);
                            let working = self.github.read(cx).busy().is_some();
                            (format!("{commits} not pushed yet"), Some((format!("Push {commits}"), !open || working)))
                        }
                    },
                    BranchPr::Missing if self.nothing_to_publish() => (String::new(), None),
                    BranchPr::Missing if self.destination.is_some() => {
                        ("Only committed changes are pushed".to_string(), Some(("Push & create PR".to_string(), busy)))
                    }
                    BranchPr::Missing => (String::new(), Some(("Try again".to_string(), busy))),
                    BranchPr::Looking | BranchPr::Off => (String::new(), None),
                };
                let form = self.body(cx) == Body::Form;
                let drafting = form && self.drafting.is_some();
                let draft = form.then(|| {
                    Button::new("draft-pull-request")
                        .small()
                        .outline()
                        .disabled(busy)
                        .label(if drafting { "Stop drafting · Alt+D" } else { "Draft · Alt+D" })
                        .tooltip("Write it from the whole diff. What you wrote yourself stays.")
                        .on_click(cx.listener(|v, _, window, cx| v.toggle_drafting(window, cx)))
                });
                let action = action.map(|(label, disabled)| primary(label, disabled || drafting, cx));
                let status =
                    if drafting { hint("Drafting it from the diff…").into_any_element() } else { status_or(&help) };
                line(status, draft.into_iter().chain(action).collect()).into_any_element()
            }
            Step::Checks => {
                let (found, failing) = match self.github.read(cx).branch_pr() {
                    BranchPr::Found(pr) => (true, pr.checks_state() == ChecksState::Failing),
                    _ => (false, false),
                };
                let mut buttons = Vec::new();
                if failing {
                    buttons.push(
                        Button::new("fix-checks")
                            .small()
                            .outline()
                            .icon(IconName::Wrench)
                            .label("Fix in thread · Alt+A")
                            .on_click(cx.listener(|v, _, _, cx| v.send_failure(cx))),
                    );
                }
                if found {
                    buttons.push(primary("Merge…".into(), false, cx));
                }
                line(status_or(""), buttons).into_any_element()
            }
            Step::Merge => {
                let github = self.github.read(cx);
                let checks = match github.branch_pr() {
                    BranchPr::Found(pr) => pr.checks_state(),
                    _ => ChecksState::None,
                };
                let unpushed = commits(self.reach.unpushed);
                let (help, button) = match checks {
                    _ if !github.can_merge() => (String::new(), None),
                    _ if self.reach.unpushed > 0 => {
                        (format!("Merging now would leave out {unpushed}"), Some(format!("Push {unpushed}")))
                    }
                    ChecksState::Failing => ("Alt+Enter merges it, though a check failed".into(), None),
                    ChecksState::Pending => ("Alt+Enter merges it, though checks are still running".into(), None),
                    ChecksState::Passing | ChecksState::None => ("Alt+Enter merges it".into(), None),
                };
                let buttons = button.map(|label| primary(label, false, cx)).into_iter().collect();
                line(status_or(&help), buttons).into_any_element()
            }
        };
        v_flex()
            .id("changes-bar")
            .flex_none()
            .gap_1()
            .px_3()
            .py_2()
            .border_t_1()
            .border_color(border)
            .children(error.map(|error| div().text_sm().text_color(danger).child(error)))
            .child(content)
            .into_any_element()
    }

    /// The pull request form, while the branch has none.
    fn render_form(&self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let busy = self.busy.is_some();
        let label = |s: String| div().text_xs().text_color(muted).child(s);
        let page = v_flex().id("changes-pr-form").test_support().size_full().overflow_y_scroll().p_4().text_sm();
        let base = self.reach.base.as_deref().unwrap_or("the base branch");
        if self.nothing_to_publish() {
            let text = if self.dirty(cx) {
                format!(
                    "Nothing to publish yet: commit your changes first (Alt+←). The branch has no commits {base} doesn't have."
                )
            } else {
                format!("Nothing to publish: the branch has no commits {base} doesn't have.")
            };
            return page.text_color(muted).child(text).into_any_element();
        }
        let Some(dest) = &self.destination else {
            let text = if busy { "Checking the GitHub account…" } else { "" };
            return page.text_color(muted).child(text).into_any_element();
        };
        let sha = dest.head.sha.get(..7).unwrap_or(&dest.head.sha);
        let from = if self.drafted { "Drafted from the diff" } else { "From the thread's overview" };
        page.child(
            v_flex()
                .w_full()
                .max_w(px(760.))
                .gap_2()
                .child(format!("{} · {sha} → {} · as {}", dest.remote.slug(), dest.base, dest.login))
                .child(label("Title · Alt+2".into()))
                .child(Input::new(&self.pr_title).disabled(busy))
                .child(label(format!("Description · Alt+3 · {from}; read it before publishing")))
                .child(Textarea::new(&self.pr_body).disabled(busy))
                .child(label(format!("Branch · Alt+1 · On {}; another name makes a new branch", self.on_branch(dest))))
                .child(Input::new(&self.pr_branch).disabled(busy)),
        )
        .into_any_element()
    }

    fn render_body(&self, cx: &mut Context<Self>) -> AnyElement {
        if matches!(self.step, Step::Review | Step::Commit) {
            let narrow = self.width.is_some_and(|w| w < px(NARROW_WIDTH));
            let files = self.render_files(narrow, cx);
            let review = div().flex_1().min_w_0().min_h_0().child(self.review.clone());
            return if narrow {
                v_flex().size_full().child(files).child(review.w_full()).into_any_element()
            } else {
                h_flex().size_full().items_start().child(files).child(review.h_full()).into_any_element()
            };
        }
        let muted = cx.theme().muted_foreground;
        let say = |text: &'static str| div().p_4().text_sm().text_color(muted).child(text).into_any_element();
        match self.body(cx) {
            Body::GitHub => self.github.clone().into_any_element(),
            _ if self.step == Step::PullRequest => self.render_form(cx),
            _ => say("This branch has no pull request yet. Alt+← goes back to make one."),
        }
    }
}

impl Focusable for ChangesView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for ChangesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.visible && self.reread && !self.reading && self.busy.is_none() {
            cx.defer_in(window, |v, window, cx| v.read_again(window, cx));
        }
        // What had the keyboard is about to go: hand it to what takes its place. (This still asks
        // about the last frame, which had it.)
        let body = self.body(cx);
        if std::mem::replace(&mut self.body, body) != body && self.focus.contains_focused(window, cx) {
            cx.defer_in(window, |v, window, cx| v.focus(window, cx));
        }
        let (bg, border) = (cx.theme().background, cx.theme().border);
        let (this, width) = (cx.entity(), self.width);
        let measure = canvas(
            move |bounds, _, cx| {
                if width != Some(bounds.size.width) {
                    cx.defer(move |cx| {
                        this.update(cx, |v, cx| {
                            v.width = Some(bounds.size.width);
                            cx.notify();
                        })
                    });
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        let terminal = self.terminal.clone().filter(|_| self.step == Step::Commit).map(|term| {
            let bg = crate::terminal::background(cx);
            div().flex_none().h(px(200.)).border_t_1().border_color(border).bg(bg).child(term)
        });
        v_flex()
            .id("changes-tab")
            .relative()
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(Self::key))
            .size_full()
            .overflow_hidden()
            .bg(bg)
            .child(self.render_steps(cx))
            .child(div().flex_1().min_h_0().w_full().child(self.render_body(cx)))
            .children(terminal)
            .child(self.render_bar(cx))
            .child(measure)
    }
}

#[cfg(test)]
mod tests {
    use super::{super::tests, Body, Step};
    use gpui_kit::{KeyDownEvent, Keystroke, TestAppContext, VisualTestContext};

    #[gpui_kit::test]
    fn checks_only_count_for_the_files_they_ran_on_and_a_held_key_never_commits(cx: &mut TestAppContext) {
        let (window, workspace, _, project) = tests::open_quiet(cx);
        let git = tests::test_repo(&project);
        std::fs::write(project.join("a"), "one").unwrap();
        git(&["add", "a"]);
        git(&["commit", "-qm", "First"]);
        std::fs::write(project.join("a"), "two").unwrap();
        let cx = &mut VisualTestContext::from_window(window, cx);
        tests::settle(cx);
        cx.simulate_keystrokes("ctrl-alt-c");
        tests::settle(cx);
        cx.simulate_input("Second");
        let view = workspace.read_with(cx, |w, _| w.change_views.values().next().cloned().unwrap());

        // Read again with nothing changed, they still count; after an edit they don't.
        let read_again = |cx: &mut VisualTestContext| {
            view.update_in(cx, |v, window, cx| v.read(window, cx));
            tests::settle(cx);
            view.read_with(cx, |v, _| v.passed)
        };
        view.update(cx, |v, _| v.passed = true);
        assert!(read_again(cx));
        std::fs::write(project.join("a"), "three!").unwrap();
        assert!(!read_again(cx));

        // Holding Alt+Enter repeats it: that must not go on to commit.
        view.update_in(cx, |v, window, cx| {
            let keystroke = Keystroke::parse("alt-enter").unwrap();
            v.key(&KeyDownEvent { keystroke, is_held: true, prefer_character_input: false }, window, cx);
        });
        tests::settle(cx);
        assert_eq!(git(&["rev-list", "--count", "HEAD"]).trim(), "1");
        cx.simulate_keystrokes("alt-enter");
        tests::settle(cx);
        assert_eq!(git(&["rev-list", "--count", "HEAD"]).trim(), "2");
        assert_eq!(git(&["status", "--porcelain"]), "");
        assert_eq!(view.read_with(cx, |v, _| v.step()), Step::Commit);

        // The keyboard stays in the tab when what had it goes: the diff, once its file is as it was.
        std::fs::write(project.join("a"), "four").unwrap();
        cx.simulate_keystrokes("alt-r alt-left");
        tests::settle(cx);
        assert_eq!(view.read_with(cx, |v, _| (v.step(), v.body)), (Step::Review, Body::Files));
        git(&["checkout", "-q", "a"]);
        cx.simulate_keystrokes("alt-r");
        tests::settle(cx);
        assert_eq!(view.read_with(cx, |v, _| v.body), Body::NoFiles);
        cx.simulate_keystrokes("alt-right");
        assert_eq!(view.read_with(cx, |v, _| v.step()), Step::Commit);
    }
}
