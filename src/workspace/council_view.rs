//! The `/council-plan` and `/council-review` dialog: pick the members on a grid, watch their
//! answers stream in side by side as tabs, then hand the chosen ones to a builder.
use super::*;
use crate::{
    changes::{Review, ReviewScope},
    council::{Handoff, Kind},
    helper::{self, Choice, MenuOption, Progress},
    working::ActivityDot,
};
use gpui_kit::component::Disableable as _;
use gpui_kit::component::Selectable as _;
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Enter, IndentInline, InlineToken, MoveDown, MoveUp, Textarea, TextareaState};
use gpui_kit::component::searchable_list::{SearchableListItem, SearchableVec};
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::text::{TextView, TextViewState};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// One member's call. Swapped out in tests.
type Ask =
    fn(Kind, &helper::Target, &std::path::Path, &str, &AtomicBool, &mut dyn FnMut(Progress)) -> anyhow::Result<String>;

enum Answer {
    Working,
    Ready,
    Failed(String),
}

struct Reply {
    choice: Choice,
    /// "Opus 5.5 · Work", "GPT-5.5", for the tab.
    label: String,
    answer: Answer,
    /// What it's doing now, while no text has come.
    activity: Option<String>,
    text: String,
    view: Entity<TextViewState>,
    scroll: ScrollHandle,
    include: bool,
    started: Instant,
    took: Option<Duration>,
    /// Bumped by Retry, so the old call's late updates are dropped.
    attempt: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Setup,
    Results,
    Handoff,
}

/// Sidebar priority when both kinds are open on one thread.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CouncilStatus {
    Attention,
    Running,
    Ready,
    Draft,
}

impl CouncilStatus {
    fn label(self) -> &'static str {
        match self {
            Self::Attention => "needs attention",
            Self::Running => "running",
            Self::Ready => "ready",
            Self::Draft => "draft",
        }
    }
}

/// The `@file` picker under the request box.
struct Mention {
    matches: Vec<String>,
    selected: usize,
}

/// A branch in the "Compare against" dropdown, by its full ref.
#[derive(Clone)]
struct Branch(String);

impl SearchableListItem for Branch {
    type Value = String;
    fn title(&self) -> SharedString {
        crate::changes::branch_name(&self.0).to_owned().into()
    }
    fn value(&self) -> &String {
        &self.0
    }
}

type Branches = SelectState<SearchableVec<Branch>>;

pub(crate) struct Council {
    focus: FocusHandle,
    workspace: WeakEntity<Workspace>,
    origin: String,
    root: PathBuf,
    kind: Kind,
    input: Entity<TextareaState>,
    scope: Option<ReviewScope>,
    latest_local: bool,
    branch_local: bool,
    /// The branch picked to compare against, as a full ref. `None`: `detected`.
    base: Option<String>,
    detected: String,
    branches: Entity<Branches>,
    /// The dropdown's focus while closed; an open one focuses its list.
    branches_closed: FocusHandle,
    /// Freshly read branches, put in the dropdown on the next render (it needs the window).
    new_branches: Option<Vec<Branch>>,
    summary: String,
    preview_id: Option<u64>,
    defaults_task: Option<Task<()>>,
    preview_task: Option<Task<()>>,
    reviewed: String,
    members: Vec<Choice>,
    replies: Vec<Reply>,
    tab: usize,
    stage: Stage,
    /// `None`: the thread the command was typed in.
    builder: Option<Choice>,
    how: Handoff,
    error: Option<String>,
    generation: usize,
    /// Set to stop every call of this run.
    cancel: Arc<AtomicBool>,
    snapshot: Option<Arc<String>>,
    mention: Option<Mention>,
    files: Option<Arc<Vec<String>>>,
    listing: bool,
    ask: Ask,
}

impl Drop for Council {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Workspace {
    pub(super) fn open_council(
        &mut self,
        id: &str,
        kind: Kind,
        prompt: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.refresh_tools(cx);
        self.load_helper_models(cx);
        let Some((project, _)) = self.state.thread(id) else { return };
        let root = project.path.clone();
        let key = (id.to_owned(), kind);
        let view = if prompt.is_empty()
            && let Some(view) = self.councils.get(&key)
        {
            view.clone()
        } else {
            let workspace = cx.entity();
            let input = cx.new(|cx| {
                TextareaState::new(window, cx).auto_grow(2, 6).default_value(prompt.to_owned()).placeholder(
                    match kind {
                        Kind::Plan => "What do you want to build? Type @ to add files.",
                        Kind::Review => "Review focus (optional). Type @ to add files.",
                    },
                )
            });
            let members = self.state.councils.get(kind.name()).cloned().unwrap_or_default();
            let view = cx.new(|cx| {
                cx.observe(&workspace, |_, _, cx| cx.notify()).detach();
                cx.subscribe(&input, |this: &mut Council, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.update_mention(cx);
                    }
                })
                .detach();
                let branches =
                    cx.new(|cx| Branches::new(SearchableVec::new(vec![]), None, window, cx).searchable(true));
                cx.subscribe(&branches, |this: &mut Council, _, event: &SelectEvent<SearchableVec<Branch>>, cx| {
                    let SelectEvent::Confirm(Some(branch)) = event else { return };
                    this.error = None;
                    this.base = Some(branch.clone());
                    this.preview(cx);
                })
                .detach();
                Council {
                    scope: None,
                    latest_local: false,
                    branch_local: true,
                    base: None,
                    detected: String::new(),
                    branches_closed: branches.focus_handle(cx),
                    branches,
                    new_branches: None,
                    summary: String::new(),
                    preview_id: None,
                    defaults_task: None,
                    preview_task: None,
                    reviewed: String::new(),
                    focus: cx.focus_handle(),
                    workspace: workspace.downgrade(),
                    origin: id.to_owned(),
                    root,
                    kind,
                    input,
                    members,
                    replies: vec![],
                    tab: 0,
                    stage: Stage::Setup,
                    builder: None,
                    how: Handoff::AskFirst,
                    error: None,
                    generation: 0,
                    cancel: Arc::default(),
                    snapshot: None,
                    mention: None,
                    files: None,
                    listing: false,
                    ask: |kind, target, root, input, cancel, on| kind.ask(target, root, input, cancel, on),
                }
            });
            if let Some(old) = self.councils.insert(key, view.clone()) {
                old.update(cx, |old, _| old.cancel.store(true, Ordering::Relaxed));
            }
            // Refresh the sidebar and resume buttons on transitions, not every streamed token.
            let mut last = view.read(cx).status();
            cx.observe(&view, move |w, view, cx| {
                let council = view.read(cx);
                let status = council.status();
                if status != last {
                    last = status;
                    if let Some(thread) = w.threads.get(&council.origin) {
                        thread.update(cx, |_, cx| cx.notify());
                    }
                    cx.notify();
                }
            })
            .detach();
            view
        };
        view.update(cx, |v, cx| v.refresh_review(cx));
        if let Some(thread) = self.threads.get(id) {
            window.focus(&view.read(cx).preferred_focus(cx), cx);
            thread.update(cx, |t, cx| {
                t.council = Some(view);
                cx.notify();
            });
            cx.notify();
        }
    }

    pub(super) fn forget_councils(&mut self, id: &str, cx: &App) {
        for kind in [Kind::Plan, Kind::Review] {
            if let Some(view) = self.councils.remove(&(id.to_owned(), kind)) {
                view.read(cx).cancel.store(true, Ordering::Relaxed);
            }
        }
    }

    fn councils_for<'a>(&'a self, id: &'a str) -> impl Iterator<Item = (Kind, &'a Entity<Council>)> + 'a {
        [Kind::Plan, Kind::Review]
            .into_iter()
            .filter_map(move |kind| self.councils.get(&(id.to_owned(), kind)).map(|view| (kind, view)))
    }

    pub(super) fn council_status(&self, id: &str, cx: &App) -> Option<String> {
        let status = self.councils_for(id).map(|(_, v)| v.read(cx).status()).min()?;
        Some(format!("Council · {}", status.label()))
    }

    pub(crate) fn council_buttons(&self, id: &str, cx: &Context<ThreadView>) -> Vec<Button> {
        self.councils_for(id)
            .map(|(kind, view)| {
                let v = view.read(cx);
                Button::new(kind.name())
                    .small()
                    .outline()
                    .label(format!("Resume {} · {}", v.title(), v.status().label()))
                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(ThreadAction::Council(kind, String::new()))))
            })
            .collect()
    }

    fn council_options(&self) -> Vec<MenuOption> {
        let agents = self.installed_tools.council_agents();
        self.helper_options()
            .into_iter()
            .filter(|o| {
                (o.choice.agent != AgentKind::Claude || o.choice.account.is_some()) && agents.contains(&o.choice.agent)
            })
            .collect()
    }

    /// Models that can open a new builder thread (requires interactive thread support, e.g. `codex-acp`).
    fn council_builder_options(&self) -> Vec<MenuOption> {
        let agents = self.installed_tools.thread_agents();
        self.helper_options()
            .into_iter()
            .filter(|o| {
                (o.choice.agent != AgentKind::Claude || o.choice.account.is_some()) && agents.contains(&o.choice.agent)
            })
            .collect()
    }
}

/// The options under their headings, in menu order.
fn sections(options: Vec<MenuOption>) -> Vec<(String, Vec<MenuOption>)> {
    let mut out: Vec<(String, Vec<MenuOption>)> = Vec::new();
    for o in options {
        match out.last_mut() {
            Some((section, list)) if *section == o.section => list.push(o),
            _ => out.push((o.section.clone(), vec![o])),
        }
    }
    out
}

/// A tab's name: the model, and the account for Claude ("Opus 5.5 · Work").
fn label(o: &MenuOption) -> String {
    match o.section.strip_prefix("Claude · ") {
        Some(account) => format!("{} · {account}", o.name),
        None if o.name.eq_ignore_ascii_case("default") => format!("{} · {}", o.section, o.name),
        None => o.name.clone(),
    }
}

fn seconds(d: Duration) -> String {
    match d.as_secs() {
        s if s < 60 => format!("{s}s"),
        s => format!("{}m {:02}s", s / 60, s % 60),
    }
}

impl Council {
    fn title(&self) -> &'static str {
        match self.kind {
            Kind::Plan => "Council plan",
            Kind::Review => "Council review",
        }
    }

    fn status(&self) -> CouncilStatus {
        if self.replies.iter().any(|r| matches!(r.answer, Answer::Working)) {
            CouncilStatus::Running
        } else if self.error.is_some() || self.replies.iter().any(|r| matches!(r.answer, Answer::Failed(_))) {
            CouncilStatus::Attention
        } else if self.stage == Stage::Setup {
            CouncilStatus::Draft
        } else {
            CouncilStatus::Ready
        }
    }

    pub(crate) fn preferred_focus(&self, cx: &App) -> FocusHandle {
        if self.stage == Stage::Setup { self.input.focus_handle(cx) } else { self.focus.clone() }
    }

    pub(crate) fn hide(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.mention = None;
        if let Some(workspace) = self.workspace.upgrade()
            && let Some(thread) = workspace.read(cx).threads.get(&self.origin).cloned()
        {
            thread.update(cx, |t, cx| {
                t.council = None;
                window.focus(&t.prompt_focus(cx), cx);
                cx.notify();
            });
            workspace.update(cx, |w, cx| w.mark_shown_seen(cx));
        }
    }

    fn review(&self) -> Option<Review> {
        let scope = self.scope?;
        Some(Review {
            scope,
            local: match scope {
                ReviewScope::Local | ReviewScope::Repo => true,
                ReviewScope::Latest => self.latest_local,
                ReviewScope::Branch => self.branch_local,
            },
            base: self.base.clone().unwrap_or_else(|| self.detected.clone()),
        })
    }

    // A scope click during detection must survive without cancelling base discovery.
    fn refresh_review(&mut self, cx: &mut Context<Self>) {
        if self.kind != Kind::Review || self.stage != Stage::Setup {
            return;
        }
        self.preview_task = None;
        self.preview_id = None;
        self.summary = "Checking changes…".into();
        let root = self.root.clone();
        self.defaults_task = Some(cx.spawn(async move |this, cx| {
            let defaults = cx
                .background_executor()
                .spawn(async move {
                    let (scope, base) = crate::changes::review_defaults(&root)?;
                    anyhow::Ok((scope, base, crate::changes::review_branches(&root)?))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.defaults_task = None;
                match defaults {
                    Ok((scope, base, branches)) => {
                        this.scope.get_or_insert(scope);
                        this.detected = base;
                        // A picked branch that's gone goes back to the default.
                        this.base = this.base.take().filter(|b| branches.contains(b));
                        this.new_branches = Some(branches.into_iter().map(Branch).collect());
                        this.preview(cx);
                    }
                    Err(e) => this.summary = e.to_string(),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn preview(&mut self, cx: &mut Context<Self>) {
        if self.stage != Stage::Setup || self.defaults_task.is_some() {
            cx.notify();
            return;
        }
        let Some(review) = self.review() else { return };
        self.preview_id = None;
        self.summary = "Checking changes…".into();
        let root = self.root.clone();
        self.preview_task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    review.collect(&root).map(|(label, changes)| {
                        let count = changes.files.len();
                        let mut summary = format!("{label} · {count} files");
                        if review.scope != ReviewScope::Repo {
                            summary.push_str(&format!(" · +{} −{}", changes.additions(), changes.deletions()));
                            if count == 0 {
                                summary.push_str(". Nothing to review here; Entire repo reviews all the code.");
                            }
                        }
                        ((count > 0).then(|| changes.review_id(&label)), summary)
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                (this.preview_id, this.summary) = result.unwrap_or_else(|e| (None, e.to_string()));
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn render_scope(&self, cx: &mut Context<Self>) -> Div {
        use ReviewScope::*;
        let mut row = h_flex().gap_2().flex_wrap().child("Review scope");
        for scope in [Local, Latest, Branch, Repo] {
            let selected = self.scope == Some(scope);
            row = row.child(
                Button::new(scope.label())
                    .small()
                    .label(scope.label())
                    .selected(selected)
                    .map(|b| if selected { b.primary() } else { b.outline() })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.error = None;
                        this.scope = Some(scope);
                        this.preview(cx);
                        window.focus(&this.input.focus_handle(cx), cx);
                    })),
            );
        }
        if let Some(review) = self.review()
            && matches!(review.scope, Latest | Branch)
        {
            row = row.child(
                Checkbox::new("local-edits").label("Include uncommitted changes").checked(review.local).on_click(
                    cx.listener(|this, on: &bool, _, cx| {
                        this.error = None;
                        if this.scope == Some(Branch) {
                            this.branch_local = *on;
                        } else {
                            this.latest_local = *on;
                        }
                        this.preview(cx);
                    }),
                ),
            );
        }
        v_flex()
            .gap_1()
            .child(row)
            .when(self.scope == Some(Branch), |el| {
                el.child(
                    h_flex().gap_2().child("Compare against").child(
                        div().flex_1().min_w_0().child(
                            Select::new(&self.branches)
                                .small()
                                .accessibility_label("Compare against")
                                .placeholder("Choose a branch")
                                .search_placeholder("Search branches"),
                        ),
                    ),
                )
            })
            .child(h_flex().gap_2().child(div().text_xs().child(self.summary.clone())).child(
                Button::new("refresh-review").small().ghost().label("Refresh").on_click(cx.listener(
                    |this, _, _, cx| {
                        this.error = None;
                        this.refresh_review(cx);
                    },
                )),
            ))
    }

    fn fill_branches(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(branches) = self.new_branches.take() else { return };
        let base = self.base.clone().unwrap_or_else(|| self.detected.clone());
        self.branches.update(cx, |select, cx| {
            select.set_items(SearchableVec::new(branches), window, cx);
            select.set_selected_value(&base, window, cx);
        });
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.run(cx);
        window.focus(&self.preferred_focus(cx), cx);
    }

    fn run(&mut self, cx: &mut Context<Self>) {
        if self.stage != Stage::Setup || (self.kind == Kind::Review && self.preview_id.is_none()) {
            return;
        }
        let review = self.review();
        let preview = self.preview_id;
        let Some(workspace) = self.workspace.upgrade() else { return };
        let options = workspace.read(cx).council_options();
        let selected: Vec<_> = options.iter().filter(|o| self.members.contains(&o.choice)).collect();
        let prompt = self.input.read(cx).value().trim().to_owned();
        if self.kind == Kind::Plan && prompt.is_empty() {
            self.error = Some("Describe what you want to build.".into());
            cx.notify();
            return;
        }
        if selected.is_empty() {
            self.error = Some("Choose at least one council member.".into());
            cx.notify();
            return;
        }
        self.members = selected.iter().map(|o| o.choice.clone()).collect();
        workspace.update(cx, |w, _| {
            w.state.councils.insert(self.kind.name().into(), self.members.clone());
            w.save();
        });
        self.error = None;
        self.mention = None;
        self.stage = Stage::Results;
        self.tab = 0;
        self.snapshot = None;
        self.cancel = Arc::default();
        self.replies = selected
            .iter()
            .map(|o| Reply {
                choice: o.choice.clone(),
                label: label(o),
                answer: Answer::Working,
                activity: Some("Collecting the project data".into()),
                text: String::new(),
                view: cx.new(|cx| TextViewState::markdown("", cx).selectable(true)),
                scroll: ScrollHandle::new(),
                include: false,
                started: Instant::now(),
                took: None,
                attempt: 0,
            })
            .collect();
        let (root, kind, generation) = (self.root.clone(), self.kind, self.generation);
        cx.spawn(async move |this, cx| {
            let snapshot = cx
                .background_executor()
                .spawn(async move { kind.snapshot(&root, &prompt, review.as_ref().zip(preview)) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                match snapshot {
                    Err(e) => {
                        this.error = Some(e.to_string());
                        this.replies.clear();
                        this.stage = Stage::Setup;
                        this.refresh_review(cx);
                    }
                    Ok((data, scope)) => {
                        this.reviewed = scope;
                        this.snapshot = Some(Arc::new(data));
                        // Stop all while the data was collected: nothing starts (Retry still can).
                        let stopped = this.cancel.load(Ordering::Relaxed);
                        for ix in 0..this.replies.len() {
                            if stopped {
                                this.finish(ix, generation, 0, Err("Stopped".into()), cx);
                            } else {
                                this.start(ix, cx);
                            }
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Ask member `ix` (again), streaming its answer into its tab.
    fn start(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(data) = self.snapshot.clone() else { return };
        if self.cancel.load(Ordering::Relaxed) {
            self.cancel = Arc::default();
        }
        let reply = &mut self.replies[ix];
        reply.attempt += 1;
        reply.answer = Answer::Working;
        reply.activity = Some("Starting".into());
        reply.text.clear();
        reply.view.update(cx, |v, cx| v.set_text("", cx));
        reply.include = false;
        reply.started = Instant::now();
        reply.took = None;
        let choice = reply.choice.clone();
        let dirs = cx.global::<helper::AccountDirs>();
        let blocked = if choice.account.as_ref().is_some_and(|a| !dirs.dirs.contains_key(a)) {
            Some("Account unavailable".to_string())
        } else {
            crate::accounts::blocked_reason(cx, choice.agent)
        };
        if let Some(reason) = blocked {
            self.finish(ix, self.generation, self.replies[ix].attempt, Err(reason), cx);
            return;
        }
        let target = helper::resolve(&choice, None, cx.global::<helper::AccountDirs>());
        let (ask, kind, cancel, root) = (self.ask, self.kind, self.cancel.clone(), self.root.clone());
        let (generation, attempt) = (self.generation, self.replies[ix].attempt);
        let (tx, rx) = smol::channel::unbounded::<Progress>();
        let work = cx.background_executor().spawn(async move {
            ask(kind, &target, &root, &data, &cancel, &mut |p| {
                let _ = tx.try_send(p);
            })
            .map_err(|e| format!("{e:#}"))
        });
        cx.spawn(async move |this, cx| {
            while let Ok(progress) = rx.recv().await {
                let mut batch = vec![progress];
                while let Ok(more) = rx.try_recv() {
                    batch.push(more);
                }
                let live = this.update(cx, |this, cx| {
                    for p in batch {
                        this.progress(ix, generation, attempt, p, cx);
                    }
                });
                if live.is_err() {
                    return;
                }
            }
            let answer = work.await;
            let _ = this.update(cx, |this, cx| this.finish(ix, generation, attempt, answer, cx));
        })
        .detach();
    }

    fn current(&mut self, ix: usize, generation: usize, attempt: usize) -> Option<&mut Reply> {
        if self.generation != generation {
            return None;
        }
        self.replies.get_mut(ix).filter(|r| r.attempt == attempt)
    }

    fn progress(&mut self, ix: usize, generation: usize, attempt: usize, p: Progress, cx: &mut Context<Self>) {
        let Some(reply) = self.current(ix, generation, attempt) else { return };
        match p {
            Progress::Status(s) => reply.activity = Some(s),
            Progress::Text(t) => {
                let offset = reply.scroll.offset().y;
                let at_bottom = offset + reply.scroll.max_offset().y < px(48.);
                reply.activity = None;
                reply.text.push_str(&t);
                reply.view.update(cx, |v, cx| v.set_text(&reply.text, cx));
                if at_bottom {
                    reply.scroll.scroll_to_bottom();
                }
            }
        }
        cx.notify();
    }

    fn finish(
        &mut self,
        ix: usize,
        generation: usize,
        attempt: usize,
        answer: Result<String, String>,
        cx: &mut Context<Self>,
    ) {
        let Some(reply) = self.current(ix, generation, attempt) else { return };
        reply.took = Some(reply.started.elapsed());
        reply.activity = None;
        match answer {
            Ok(text) => {
                // The final answer replaces what streamed (Antigravity streams its working).
                if text != reply.text {
                    reply.text = text;
                    reply.view.update(cx, |v, cx| v.set_text(&reply.text, cx));
                }
                reply.answer = Answer::Ready;
                reply.include = true;
            }
            Err(e) => reply.answer = Answer::Failed(e),
        }
        cx.notify();
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        self.cancel.store(true, Ordering::Relaxed);
        cx.notify();
    }

    fn edit_request(&mut self, cx: &mut Context<Self>) {
        self.cancel.store(true, Ordering::Relaxed);
        self.generation += 1;
        self.replies.clear();
        self.builder = None;
        self.stage = Stage::Setup;
        self.refresh_review(cx);
        self.error = None;
        cx.notify();
    }

    fn selected(&self) -> Vec<(String, String)> {
        self.replies
            .iter()
            .filter(|r| r.include && matches!(r.answer, Answer::Ready))
            .map(|r| (r.label.clone(), r.text.clone()))
            .collect()
    }

    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else { return };
        let focus = format!("{}{}", self.reviewed, self.input.read(cx).value().trim());
        let Some(message) = self.kind.handoff(&focus, &self.selected(), self.how) else {
            return;
        };
        let result = workspace.update(cx, |w, cx| -> anyhow::Result<()> {
            let (project, _) = w.state.thread(&self.origin).ok_or_else(|| anyhow::anyhow!("Thread unavailable"))?;
            let project_id = project.id.clone();
            let origin = w.threads.get(&self.origin).ok_or_else(|| anyhow::anyhow!("Thread unavailable"))?;
            let agent = self.builder.as_ref().map_or(origin.read(cx).agent_kind, |c| c.agent);
            if let Some(reason) = crate::accounts::sync_blocked_reason(cx, agent) {
                anyhow::bail!("{reason}");
            }
            let id = if let Some(choice) = &self.builder {
                anyhow::ensure!(
                    w.council_builder_options().iter().any(|o| o.choice == *choice),
                    "Choose an available model."
                );
                let id = w.state.new_thread(&project_id).unwrap();
                let meta = w.state.thread_mut(&id).unwrap();
                meta.agent = choice.agent;
                meta.account = choice.account.clone();
                meta.model = Some(choice.model.clone());
                id
            } else {
                self.origin.clone()
            };
            let origin = origin.clone();
            let thread =
                w.ensure_thread(&id, window, cx).ok_or_else(|| anyhow::anyhow!("Could not open the builder"))?;
            origin.update(cx, |t, cx| {
                t.council = None;
                cx.notify();
            });
            w.open_thread(&id, window, cx);
            thread.update(cx, |t, cx| t.send(&message, cx));
            w.councils.remove(&(self.origin.clone(), self.kind));
            Ok(())
        });
        if let Err(e) = result {
            self.error = Some(e.to_string());
            cx.notify();
        }
    }

    // ---------- @file mentions ----------

    fn mention_query(&self, cx: &App) -> Option<(std::ops::Range<usize>, String)> {
        let input = self.input.read(cx);
        let tokens: Vec<_> = input.tokens().iter().map(|t| t.range()).collect();
        crate::composer::query_at(&input.value(), input.cursor(), &tokens)
    }

    fn update_mention(&mut self, cx: &mut Context<Self>) {
        let Some((_, query)) = self.mention_query(cx) else {
            if self.mention.take().is_some() {
                cx.notify();
            }
            return;
        };
        if self.files.is_none() && !self.listing {
            self.listing = true;
            let root = self.root.clone();
            cx.spawn(async move |this, cx| {
                let files = cx.background_executor().spawn(async move { crate::composer::list_files(&root) }).await;
                let _ = this.update(cx, |this, cx| {
                    this.listing = false;
                    this.files = Some(Arc::new(files));
                    if this.mention.is_some() {
                        this.update_mention(cx);
                    }
                });
            })
            .detach();
        }
        let matches = self
            .files
            .as_ref()
            .map(|files| crate::composer::rank(files, &query, crate::composer::SHOWN))
            .unwrap_or_default();
        self.mention = Some(Mention { matches, selected: 0 });
        cx.notify();
    }

    fn move_mention(&mut self, by: isize, cx: &mut Context<Self>) -> bool {
        let Some(m) = &mut self.mention else { return false };
        if m.matches.is_empty() {
            return false;
        }
        m.selected = (m.selected as isize + by).rem_euclid(m.matches.len() as isize) as usize;
        cx.notify();
        true
    }

    /// Put the picked file in place of the `@query`, as a chip. While the files are still being
    /// listed the key is held (true).
    fn accept_mention(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.mention.is_some() && self.files.is_none() {
            return true;
        }
        let Some(path) = self.mention.as_ref().and_then(|m| m.matches.get(m.selected).cloned()) else {
            return false;
        };
        self.mention = None;
        let Some((range, _)) = self.mention_query(cx) else { return false };
        let text = crate::composer::mention_text(&path);
        let token = InlineToken::new(path.clone(), text.clone()).with_label(path);
        self.input.update(cx, |input, cx| {
            if input.replace_range_with_token(range.clone(), token, window, cx).is_err() {
                input.set_selected_range(range, cx);
                input.replace(text, window, cx);
            }
            input.insert(" ", window, cx);
        });
        cx.notify();
        true
    }

    fn render_mention(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let picker = self.mention.as_ref()?;
        let theme = cx.theme();
        let (popover, border, muted, selected_bg) = (theme.popover, theme.border, theme.muted_foreground, theme.accent);
        let empty = match &self.files {
            None => Some("Listing files…"),
            Some(_) if picker.matches.is_empty() => Some("No matching files"),
            Some(_) => None,
        };
        let list = v_flex()
            .absolute()
            .top_full()
            .left_0()
            .right_0()
            .mt_1()
            .p_1()
            .rounded_lg()
            .border_1()
            .border_color(border)
            .bg(popover)
            .shadow_md()
            .when_some(empty, |el, text| el.child(div().px_2().py_1().text_color(muted).child(text)))
            .children(picker.matches.iter().enumerate().map(|(ix, path)| {
                let (dir, name) = match path.rsplit_once('/') {
                    Some((dir, name)) => (dir.to_string(), name.to_string()),
                    None => (String::new(), path.clone()),
                };
                h_flex()
                    .id(("council-mention", ix))
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .when(ix == picker.selected, |el| el.bg(selected_bg))
                    .child(gpui_kit::component::Icon::new(IconName::File).xsmall())
                    .child(name)
                    .child(div().text_xs().text_color(muted).truncate().child(dir))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(m) = &mut this.mention {
                            m.selected = ix;
                        }
                        this.accept_mention(window, cx);
                    }))
            }));
        Some(gpui_kit::deferred(list).with_priority(1).into_any_element())
    }

    // ---------- rendering ----------

    /// The request box, with `@file` chips and the picker.
    fn render_input(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let (chip, chip_fg) = (cx.theme().primary.opacity(0.16), cx.theme().foreground);
        v_flex()
            .relative()
            .capture_action(cx.listener(|this, _: &MoveUp, _, cx| {
                if this.move_mention(-1, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &MoveDown, _, cx| {
                if this.move_mention(1, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, enter: &Enter, window, cx| {
                if !enter.shift && this.accept_mention(window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &IndentInline, window, cx| {
                if this.accept_mention(window, cx) {
                    cx.stop_propagation();
                }
            }))
            .rounded_md()
            .border_1()
            .border_color(if self.input.focus_handle(cx).is_focused(window) {
                cx.theme().primary
            } else {
                cx.theme().border
            })
            .bg(cx.theme().secondary)
            .p_2()
            .child(Textarea::new(&self.input).appearance(false).token(move |token, _, _| {
                h_flex()
                    .gap_1()
                    .px_1()
                    .rounded_sm()
                    .bg(chip)
                    .text_color(chip_fg)
                    .child(gpui_kit::component::Icon::new(IconName::File).xsmall())
                    .child(token.token().label().clone())
            }))
            .child(crate::caret::overlay_growing(&self.input, cx.theme().secondary))
            .children(self.render_mention(cx))
    }

    /// Every model, one row per account or agent, as chips to click. `id` keeps the two grids'
    /// buttons apart; `pick` is what a click does.
    fn render_grid(
        &self,
        id: &'static str,
        options: Vec<MenuOption>,
        picked: impl Fn(&Choice) -> bool,
        pick: fn(&mut Self, Choice),
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let muted = cx.theme().muted_foreground;
        let mut rows = v_flex().id(id).gap_2().overflow_y_scroll();
        let mut ix = 0usize;
        for (section, models) in sections(options) {
            let mut chips = h_flex().flex_1().flex_wrap().gap_1();
            for o in models {
                let on = picked(&o.choice);
                let choice = o.choice;
                chips = chips.child(
                    Button::new((id, ix))
                        .small()
                        .label(o.name)
                        .selected(on)
                        .map(|b| if on { b.primary() } else { b.outline() })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            pick(this, choice.clone());
                            this.error = None;
                            cx.notify();
                        })),
                );
                ix += 1;
            }
            rows = rows.child(
                h_flex()
                    .items_start()
                    .gap_3()
                    .child(div().w(px(150.)).flex_none().pt_0p5().text_color(muted).truncate().child(section))
                    .child(chips),
            );
        }
        if ix == 0 {
            rows = rows.child(div().text_color(muted).child("Loading models…"));
        }
        rows
    }

    fn render_setup(&self, height: Pixels, window: &Window, cx: &mut Context<Self>) -> (Div, Div) {
        let muted = cx.theme().muted_foreground;
        let Some(workspace) = self.workspace.upgrade() else { return (v_flex(), h_flex()) };
        let options = workspace.read(cx).council_options();
        let hint = match self.kind {
            Kind::Plan => "Each model gets your request, the project's file list and any @files. Nothing else.",
            Kind::Review if self.scope == Some(ReviewScope::Repo) => {
                "Each model gets your focus, the file list and any @files, then reads the code itself, uncommitted edits included. A focus helps on a big repo."
            }
            Kind::Review => {
                "Each model gets your focus, the selected diff (local edits include up to 200 untracked files ≤512 KiB each) and any @files."
            }
        };
        let files = crate::council::mentions(&self.input.read(cx).value());
        let missing: Vec<_> =
            self.members.iter().filter(|c| !options.iter().any(|o| o.choice == **c)).map(|c| c.model.clone()).collect();
        let count = self.members.len() - missing.len();
        let grid = self.render_grid(
            "members",
            options,
            |c| self.members.contains(c),
            |this, choice| {
                if this.members.contains(&choice) {
                    this.members.retain(|c| *c != choice);
                } else {
                    this.members.push(choice);
                }
            },
            cx,
        );
        let body = v_flex()
            .gap_2()
            .when(self.kind == Kind::Review, |el| el.child(self.render_scope(cx)))
            .child(self.render_input(window, cx))
            .child(div().text_xs().text_color(muted).child(hint))
            .when(!files.is_empty(), |el| {
                el.child(div().text_xs().text_color(muted).child(format!("Files sent along: {}", files.join(", "))))
            })
            .child(
                h_flex()
                    .mt_1()
                    .justify_between()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("Council members"))
                    .child(h_flex().gap_2().child(div().text_color(muted).child(format!("{count} selected"))).when(
                        !self.members.is_empty(),
                        |el| {
                            el.child(Button::new("clear-members").small().ghost().label("Clear").on_click(cx.listener(
                                |this, _, _, cx| {
                                    this.members.clear();
                                    cx.notify();
                                },
                            )))
                        },
                    )),
            )
            .child(grid.max_h(height))
            .when(!missing.is_empty(), |el| {
                el.child(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .child(format!("Unavailable or still loading (skipped): {}", missing.join(", "))),
                )
            });
        let footer = h_flex().gap_2().justify_end().child(
            Button::new("run-council")
                .primary()
                .disabled(count == 0 || (self.kind == Kind::Review && self.preview_id.is_none()))
                .tooltip("Ctrl+Enter")
                .label(if count == 0 { "Run council".to_string() } else { format!("Run council ({count})") })
                .on_click(cx.listener(|this, _, window, cx| {
                    this.submit(window, cx);
                })),
        );
        (body, footer)
    }

    fn render_results(&self, height: Pixels, cx: &mut Context<Self>) -> (Div, Div) {
        let theme = cx.theme();
        let (muted, danger, accent, success) = (theme.muted_foreground, theme.danger, theme.primary, theme.success);
        let view = cx.entity().downgrade();
        let tabs = TabBar::new("council-tabs")
            .underline()
            .selected_index(self.tab.min(self.replies.len().saturating_sub(1)))
            .on_click(move |ix: &usize, _, cx| {
                let _ = view.update(cx, |v, cx| {
                    v.tab = *ix;
                    cx.notify();
                });
            })
            .children(self.replies.iter().map(|r| {
                let status = match &r.answer {
                    Answer::Working => ActivityDot::new().xsmall().into_any_element(),
                    Answer::Ready => Icon::new(IconName::CircleCheck).xsmall().text_color(success).into_any_element(),
                    Answer::Failed(_) => Icon::new(IconName::CircleX).xsmall().text_color(danger).into_any_element(),
                };
                Tab::new().label(r.label.clone()).prefix(div().pl_2().child(status)).when(r.include, |t| {
                    t.suffix(div().pr_2().child(Icon::new(IconName::Check).xsmall().text_color(accent)))
                })
            }));
        let mut body = v_flex()
            .gap_2()
            .child(
                div()
                    .text_color(muted)
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .child(self.input.read(cx).value().replace('\n', " ")),
            )
            .child(tabs);
        if let Some((ix, r)) = self.replies.get(self.tab).map(|r| (self.tab, r)) {
            let status = match (&r.answer, &r.activity) {
                (Answer::Working, Some(a)) => format!("{a}…"),
                (Answer::Working, None) => "Writing…".into(),
                (Answer::Ready, _) => format!("Ready in {}", r.took.map(seconds).unwrap_or_default()),
                (Answer::Failed(_), _) => "Failed".into(),
            };
            let mut head = h_flex()
                .gap_2()
                .child(div().font_weight(FontWeight::SEMIBOLD).child(r.label.clone()))
                .child(div().text_color(muted).child(status))
                .child(div().flex_1());
            match &r.answer {
                Answer::Ready => {
                    head = head.child(
                        Checkbox::new(("include", ix))
                            .label(format!("Include this {}", self.kind.noun()))
                            .checked(r.include)
                            .on_click(cx.listener(move |this, on: &bool, _, cx| {
                                this.replies[ix].include = *on;
                                cx.notify();
                            })),
                    )
                }
                Answer::Failed(_) => {
                    head = head.child(
                        Button::new(("retry", ix))
                            .small()
                            .label("Retry")
                            .on_click(cx.listener(move |this, _, _, cx| this.start(ix, cx))),
                    )
                }
                Answer::Working => {}
            }
            let content = match &r.answer {
                Answer::Failed(e) => div().text_color(danger).child(e.clone()).into_any_element(),
                Answer::Working if r.text.is_empty() => {
                    div().text_color(muted).child("Waiting for the first words…").into_any_element()
                }
                _ => TextView::new(&r.view).selectable(true).into_any_element(),
            };
            body = body.child(head).child(
                div()
                    .id(("answer", ix))
                    .h(height)
                    .p_2()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border)
                    .overflow_y_scroll()
                    .track_scroll(&r.scroll)
                    .child(content),
            );
        }
        let working = self.replies.iter().filter(|r| matches!(r.answer, Answer::Working)).count();
        let count = self.selected().len();
        let noun = if count == 1 { self.kind.noun().to_string() } else { format!("{}s", self.kind.noun()) };
        let footer = h_flex()
            .gap_2()
            .child(div().text_color(muted).child(if working > 0 {
                format!("{working} of {} still working", self.replies.len())
            } else {
                format!("{count} of {} selected", self.replies.len())
            }))
            .child(div().flex_1())
            .child(Button::new("reset").label("Edit request").on_click(cx.listener(|this, _, window, cx| {
                this.edit_request(cx);
                window.focus(&this.preferred_focus(cx), cx);
            })))
            .when(working > 0, |el| {
                el.child(Button::new("stop").label("Stop all").on_click(cx.listener(|this, _, _, cx| this.stop(cx))))
            })
            .child(
                Button::new("choose-builder")
                    .primary()
                    .disabled(count == 0)
                    .label(format!("Continue with {count} {noun}"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.stage = Stage::Handoff;
                        cx.notify();
                    })),
            );
        (body, footer)
    }

    fn render_handoff(&self, height: Pixels, cx: &mut Context<Self>) -> (Div, Div) {
        let theme = cx.theme();
        let (muted, accent, border, hover) = (theme.muted_foreground, theme.primary, theme.border, theme.secondary);
        let Some(workspace) = self.workspace.upgrade() else { return (v_flex(), h_flex()) };
        let w = workspace.read(cx);
        let count = self.selected().len();
        let modes = match self.kind {
            Kind::Plan => [
                (
                    Handoff::AskFirst,
                    "Compare, ask, then build",
                    "Sums up where the plans agree and differ, asks you about each open choice with its recommendation, and builds once you answer.",
                ),
                (Handoff::Proceed, "Build now", "Merges the plans with its own judgment and starts implementing."),
            ],
            Kind::Review => [
                (
                    Handoff::AskFirst,
                    "Verify, then ask",
                    "Checks each finding against the code, recommends which to fix, and waits for your go-ahead.",
                ),
                (Handoff::Proceed, "Verify and fix", "Fixes the findings that hold up and says which it dropped."),
            ],
        };
        let mut mode_row = h_flex().gap_2();
        for (ix, (how, title, detail)) in modes.into_iter().enumerate() {
            let on = self.how == how;
            mode_row = mode_row.child(
                v_flex()
                    .id(("mode", ix))
                    .flex_1()
                    .gap_1()
                    .p_2()
                    .rounded_md()
                    .border_1()
                    .border_color(if on { accent } else { border })
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .when(on, |d| d.text_color(accent))
                            .child(format!("{} {title}", if on { "●" } else { "○" })),
                    )
                    .child(div().text_xs().text_color(muted).child(detail))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.how = how;
                        cx.notify();
                    })),
            );
        }
        let here = w.threads.get(&self.origin).map(|t| {
            let t = t.read(cx);
            let agent = if t.agent_kind == AgentKind::Claude {
                format!("Claude · {}", t.account_name)
            } else {
                t.agent_kind.label().into()
            };
            format!("This thread · {agent} · {}", t.model_label())
        });
        let options = w.council_builder_options();
        let grid = self.render_grid(
            "builder",
            options,
            |c| self.builder.as_ref() == Some(c),
            |this, choice| this.builder = Some(choice),
            cx,
        );
        let noun = if count == 1 { self.kind.noun().to_string() } else { format!("{}s", self.kind.noun()) };
        let body = v_flex()
            .gap_2()
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(format!("What should the builder do with {count} {noun}?")),
            )
            .child(mode_row)
            .child(div().mt_1().font_weight(FontWeight::SEMIBOLD).child("Who builds it"))
            .when_some(here, |el, here| {
                el.child(
                    h_flex().child(
                        Button::new("current")
                            .small()
                            .label(here)
                            .selected(self.builder.is_none())
                            .map(|b| if self.builder.is_none() { b.primary() } else { b.outline() })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.builder = None;
                                cx.notify();
                            })),
                    ),
                )
            })
            .child(div().text_color(muted).child("Or start a new thread with"))
            .child(grid.max_h(height));
        let footer = h_flex()
            .gap_2()
            .justify_end()
            .child(Button::new("back").label("Back").on_click(cx.listener(|this, _, _, cx| {
                this.stage = Stage::Results;
                this.error = None;
                cx.notify();
            })))
            .child(
                Button::new("send-council")
                    .primary()
                    .label("Send")
                    .on_click(cx.listener(|this, _, window, cx| this.send(window, cx))),
            );
        (body, footer)
    }
}

impl Render for Council {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.fill_branches(window, cx);
        let danger = cx.theme().danger;
        let height = (window.viewport_size().height * 0.55).clamp(px(220.), px(640.));
        let (body, footer) = match self.stage {
            Stage::Setup => self.render_setup(height, window, cx),
            Stage::Results => self.render_results(height, cx),
            Stage::Handoff => self.render_handoff(height, cx),
        };
        v_flex()
            .id("session-council")
            .debug_selector(|| "session-council".into())
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let k = &event.keystroke;
                if k.key == "enter"
                    && k.modifiers.control
                    && !k.modifiers.shift
                    && !k.modifiers.alt
                    && !k.modifiers.platform
                    && this.stage == Stage::Setup
                    && this.input.focus_handle(cx).is_focused(window)
                {
                    cx.stop_propagation();
                    if !event.is_held {
                        this.submit(window, cx);
                    }
                    return;
                }
                // Escape closes an open branch dropdown first.
                let branches_open = this.branches.focus_handle(cx) != this.branches_closed;
                if event.keystroke.key == "escape" && !branches_open {
                    if !event.is_held && this.mention.take().is_none() {
                        this.hide(window, cx);
                    }
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .size_full()
            .overflow_y_scroll()
            .bg(cx.theme().background)
            .p_3()
            .gap_3()
            .text_sm()
            .child(
                h_flex().justify_between().child(div().font_weight(FontWeight::SEMIBOLD).child(self.title())).child(
                    Button::new("hide-council")
                        .small()
                        .ghost()
                        .label("Hide")
                        .on_click(cx.listener(|this, _, window, cx| this.hide(window, cx))),
                ),
            )
            .child(body.flex_none())
            .when_some(self.error.clone(), |s, e| s.child(div().text_color(danger).child(e)))
            .child(footer.flex_wrap().flex_none())
    }
}

#[cfg(test)]
mod tests {
    use super::{Answer, Handoff, Stage, State, helper};
    use gpui_kit::{TestAppContext, VisualTestContext, test::TestWindowExt as _};

    #[gpui_kit::test]
    fn council_shows_pending_question_and_preserves_draft(cx: &mut TestAppContext) {
        use crate::council::Kind;
        let (window, workspace, _, _) = super::super::tests::open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let (thread, id) = workspace.update_in(cx, |w, window, cx| {
            w.window_active = true;
            let id = w.active.clone().unwrap();
            w.open_council(&id, Kind::Plan, "draft", window, cx);
            (w.threads[&id].clone(), id)
        });
        thread.update(cx, |t, cx| t.handle(crate::agent::AgentEvent::PermissionRequested(crate::agent::PermissionRequest {
            id: "q1".into(), tool_name: "AskUserQuestion".into(), tool_use_id: None, description: None,
            input: serde_json::json!({"questions":[{"question":"Which?", "header":"Choose", "multiSelect":false, "options":[{"label":"Yes","description":""}]}]}),
            suggestions: vec![], reason: None, no_standing_grant: false,
        }), cx));
        cx.update(|window, cx| window.render_frame(cx));
        workspace.read_with(cx, |w, _| assert!(w.state.thread(&id).unwrap().1.unseen.is_some()));
        cx.update(|window, cx| window.click(gpui_kit::SharedString::from("show-pending-thread"), cx));
        cx.update(|window, cx| window.render_frame(cx));
        assert!(cx.debug_bounds("question-panel").is_some());
        workspace.read_with(cx, |w, cx| {
            assert!(w.state.thread(&id).unwrap().1.unseen.is_none());
            assert_eq!(w.councils[&(id, Kind::Plan)].read(cx).input.read(cx).value().as_ref(), "draft");
        });
    }

    #[gpui_kit::test]
    fn both_council_prompts_animate_typed_letters(cx: &mut TestAppContext) {
        use crate::council::Kind;
        let (window, workspace, _, _root) = super::super::tests::open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        cx.update(|_, cx| crate::caret::init(cx));
        for kind in [Kind::Plan, Kind::Review] {
            workspace.update_in(cx, |w, window, cx| {
                let id = w.active.clone().unwrap();
                w.open_council(&id, kind, "hell", window, cx);
            });
            cx.update(|window, cx| window.render_frame(cx));
            cx.simulate_keystrokes("end");
            cx.update(|window, cx| window.render_frame(cx));
            cx.simulate_keystrokes("o");
            cx.update(|window, cx| window.render_frame(cx));
            assert_eq!(cx.update(|_, cx| crate::caret::growing_letters(cx)), 1);
            cx.simulate_keystrokes("backspace");
            cx.update(|window, cx| window.render_frame(cx));
            assert_eq!(cx.update(|_, cx| crate::caret::growing_letters(cx)), 0);
        }
    }

    #[gpui_kit::test]
    fn councils_follow_their_threads_and_escape_preserves_the_draft(cx: &mut TestAppContext) {
        use crate::council::Kind;
        let (window, workspace, _, _root) = super::super::tests::open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let (first, plan) = workspace.update_in(cx, |w, window, cx| {
            let id = w.active.clone().unwrap();
            w.open_council(&id, Kind::Plan, "draft one", window, cx);
            (id.clone(), w.councils[&(id, Kind::Plan)].clone())
        });
        cx.update(|window, cx| window.render_frame(cx));
        assert!(cx.debug_bounds("session-council").is_some());
        let second = workspace.update_in(cx, |w, window, cx| {
            let project = w.active_project().unwrap().id.clone();
            w.new_thread(&project, window, cx);
            w.active.clone().unwrap()
        });
        cx.update(|window, cx| window.render_frame(cx));
        assert!(cx.debug_bounds("session-council").is_none());
        workspace.update_in(cx, |w, window, cx| {
            w.open_council(&second, Kind::Review, "draft two", window, cx);
            w.open_thread(&first, window, cx);
        });
        cx.update(|window, cx| window.render_frame(cx));
        assert!(cx.update(|window, cx| plan.read(cx).preferred_focus(cx).is_focused(window)));
        cx.simulate_keystrokes("escape");
        cx.update(|window, cx| window.render_frame(cx));
        assert!(cx.debug_bounds("session-council").is_none());
        cx.update(|window, cx| window.click(gpui_kit::SharedString::from("council-plan"), cx));
        cx.run_until_parked();
        workspace.update_in(cx, |w, window, cx| {
            assert_eq!(w.councils.len(), 2);
            assert_eq!(w.active_thread().unwrap().read(cx).council.as_ref(), Some(&plan));
            assert_eq!(plan.read(cx).input.read(cx).value().as_ref(), "draft one");
            w.delete_thread(&first, window, cx);
            assert!(plan.read(cx).cancel.load(std::sync::atomic::Ordering::Relaxed));
            assert_eq!(w.councils.len(), 1);
            assert_eq!(w.councils[&(second, Kind::Review)].read(cx).input.read(cx).value().as_ref(), "draft two");
        });
    }

    #[gpui_kit::test]
    fn background_councils_finish_in_their_own_sessions(cx: &mut TestAppContext) {
        use crate::council::Kind;
        let (window, workspace, _, _root) = super::super::tests::open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let ids = workspace.update_in(cx, |w, window, cx| {
            let first = w.active.clone().unwrap();
            let project = w.active_project().unwrap().id.clone();
            w.open_council(&first, Kind::Plan, "first request", window, cx);
            w.new_thread(&project, window, cx);
            let second = w.active.clone().unwrap();
            w.open_council(&second, Kind::Plan, "second request", window, cx);
            [first, second]
        });
        let member = workspace.read_with(cx, |w, _| w.council_options()[0].choice.clone());
        cx.update(|_, cx| {
            for id in &ids {
                let view = workspace.read(cx).councils[&(id.clone(), Kind::Plan)].clone();
                view.update(cx, |v, cx| {
                    v.members = vec![member.clone()];
                    v.ask = |_, _, _, data, _, _| Ok(data.to_owned());
                    v.run(cx);
                });
            }
            for id in &ids {
                assert_eq!(workspace.read(cx).council_status(id, cx).as_deref(), Some("Council · running"));
            }
        });
        cx.run_until_parked();
        workspace.read_with(cx, |w, cx| {
            assert_eq!(w.active.as_ref(), Some(&ids[1]));
            for (id, request) in ids.iter().zip(["first request", "second request"]) {
                assert_eq!(w.council_status(id, cx).as_deref(), Some("Council · ready"));
                let view = w.councils[&(id.clone(), Kind::Plan)].read(cx);
                assert!(view.selected()[0].1.contains(request));
            }
        });
    }

    #[gpui_kit::test]
    fn council_streams_answers_and_sends_selected_ones_to_new_thread(cx: &mut TestAppContext) {
        let (window, workspace, paths, root) = super::super::tests::open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        std::fs::write(root.join("notes.md"), "remember the cache\n").unwrap();
        let thread = workspace.read_with(cx, |w, _| w.active_thread().unwrap());
        thread.update_in(cx, |t, window, cx| {
            t.set_prompt("/council-plan add search using @notes.md", window, cx);
            t.submit(window, cx);
        });
        cx.run_until_parked();
        let (view, choices) = workspace.read_with(cx, |w, _| {
            let view = w.councils.values().next().unwrap().clone();
            let choices = w.council_options().into_iter().take(3).map(|o| o.choice).collect::<Vec<_>>();
            (view, choices)
        });
        assert!(choices.len() >= 2);
        view.update(cx, |v, cx| {
            assert_eq!(v.input.read(cx).value().to_string(), "add search using @notes.md");
            v.members = choices.clone();
            v.ask = |_, target, _, data, _, on| {
                assert!(data.contains("add search") && data.contains("remember the cache"));
                let helper::Target::Claude { model, .. } = target else { panic!() };
                on(helper::Progress::Status("Thinking".into()));
                on(helper::Progress::Text("draft ".into()));
                Ok(format!("proposal-for-{model}!"))
            };
        });
        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_keystrokes("ctrl-enter");
        cx.run_until_parked();
        assert_eq!(State::load(&paths).unwrap().councils["council-plan"], choices);
        cx.update(|window, cx| window.render_frame(cx));
        view.update(cx, |v, cx| {
            assert_eq!(v.replies.len(), choices.len());
            assert!(v.replies.iter().all(|r| matches!(r.answer, Answer::Ready) && r.include));
            assert_eq!(v.replies[0].text, format!("proposal-for-{}!", choices[0].model));
            assert_eq!(v.selected().len(), choices.len());
            v.replies[1].include = false;
            v.stage = Stage::Handoff;
            v.how = Handoff::Proceed;
            v.builder = Some(choices[1].clone());
            cx.notify();
        });
        cx.update(|window, cx| window.render_frame(cx));
        workspace.update(cx, |w, _| w.scripted = Some(vec![]));
        view.update_in(cx, |v, window, cx| v.send(window, cx));
        cx.run_until_parked();
        workspace.read_with(cx, |w, cx| {
            let active = w.active_thread().unwrap();
            assert_ne!(active, thread);
            assert_eq!(active.read(cx).model_choice.as_ref(), Some(&choices[1].model));
            let sent = active.read(cx).recent_requests(1).join("");
            assert!(sent.contains("then implement it"));
            assert!(sent.contains(&format!("proposal-for-{}!", choices[0].model)));
            assert!(!sent.contains(&format!("proposal-for-{}!", choices[1].model)));
            assert!(w.councils.is_empty());
        });
    }

    #[gpui_kit::test]
    fn review_refresh_keeps_scope_and_recovers_from_a_hidden_stale_preview(cx: &mut TestAppContext) {
        use crate::{changes::ReviewScope, council::Kind};
        let (window, workspace, _, root) = super::super::tests::open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let git = |args: &[&str]| {
            assert!(std::process::Command::new("git").current_dir(&root).args(args).status().unwrap().success())
        };
        git(&["init", "-q"]);
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--no-gpg-sign",
            "--allow-empty",
            "-qm",
            "initial",
        ]);
        for name in ["refs/remotes/origin/main", "refs/remotes/origin/dev"] {
            git(&["update-ref", name, "HEAD"]);
        }
        git(&["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"]);
        std::fs::write(root.join("new.rs"), "draft").unwrap();
        let (view, id) = workspace.update_in(cx, |w, window, cx| {
            let id = w.active.clone().unwrap();
            w.open_council(&id, Kind::Review, "", window, cx);
            let view = w.councils[&(id.clone(), Kind::Review)].clone();
            let member = w.council_options()[0].choice.clone();
            view.update(cx, |v, cx| {
                v.members = vec![member];
                v.ask = |_, _, _, _, _, _| panic!("stale preview sent");
                v.scope = Some(ReviewScope::Branch);
                v.preview(cx);
            });
            (view, id)
        });
        cx.run_until_parked();
        git(&["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/dev"]);
        view.update(cx, |v, cx| {
            assert_eq!(v.detected, "refs/remotes/origin/main");
            assert_eq!(v.scope, Some(ReviewScope::Branch));
            assert!(v.preview_id.is_some());
            v.refresh_review(cx);
        });
        cx.run_until_parked();
        std::fs::write(root.join("new.rs"), "changed").unwrap();
        cx.update(|window, cx| window.render_frame(cx));
        let shown = |v: &super::Council, cx: &gpui_kit::App| v.branches.read(cx).selected_value().cloned();
        let dev = Some("refs/remotes/origin/dev".to_string());
        view.update(cx, |v, cx| {
            assert_eq!(shown(v, cx), dev);
            v.branches.update(cx, |_, cx| {
                cx.emit(super::SelectEvent::Confirm(Some("refs/remotes/origin/main".to_string())));
            });
        });
        cx.run_until_parked();
        // A picked branch outlives a refresh, until the branch is gone.
        view.update(cx, |v, cx| {
            assert!(v.summary.contains("vs origin/main"));
            v.refresh_review(cx);
        });
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |v, _| v.review().unwrap().base), "refs/remotes/origin/main");
        git(&["update-ref", "-d", "refs/remotes/origin/main"]);
        view.update(cx, |v, cx| v.refresh_review(cx));
        cx.run_until_parked();
        cx.update(|window, cx| window.render_frame(cx));
        view.read_with(cx, |v, cx| assert_eq!(shown(v, cx), dev));
        // Escape closes the open dropdown, then the dialog.
        let branches = view.read_with(cx, |v, _| v.branches.clone());
        let open = |cx: &mut VisualTestContext| {
            view.read_with(cx, |v, cx| gpui_kit::Focusable::focus_handle(&v.branches, cx) != v.branches_closed)
        };
        cx.update(|window, cx| branches.update(cx, |b, cx| b.focus(window, cx)));
        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.update(|window, cx| window.render_frame(cx));
        assert!(open(cx));
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(!open(cx));
        let thread = workspace.read_with(cx, |w, _| w.threads[&id].clone());
        assert!(thread.read_with(cx, |t, _| t.council.is_some()));
        std::fs::write(root.join("new.rs"), "changed again").unwrap();
        view.update_in(cx, |v, window, cx| {
            assert_eq!(v.detected, "refs/remotes/origin/dev");
            v.run(cx);
            v.hide(window, cx);
        });
        cx.run_until_parked();
        workspace.update_in(cx, |w, window, cx| w.open_council(&id, Kind::Review, "", window, cx));
        cx.run_until_parked();
        view.read_with(cx, |v, _| {
            assert!(v.error.as_deref().unwrap().contains("Changes since preview"));
            assert!(v.preview_id.is_some());
        });
    }

    #[gpui_kit::test]
    fn clean_council_review_submits_latest_commit(cx: &mut TestAppContext) {
        use crate::{changes::ReviewScope, council::Kind};
        let (window, workspace, _, root) = super::super::tests::open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        std::fs::write(root.join("new.rs"), "committed change\n").unwrap();
        for args in [
            &["init", "-q"][..],
            &["add", "-A"],
            &["-c", "user.name=Test", "-c", "user.email=test@example.com", "commit", "--no-gpg-sign", "-qm", "initial"],
        ] {
            assert!(std::process::Command::new("git").current_dir(&root).args(args).status().unwrap().success());
        }
        let view = workspace.update_in(cx, |w, window, cx| {
            let id = w.active.clone().unwrap();
            w.open_council(&id, Kind::Review, "", window, cx);
            let view = w.councils[&(id, Kind::Review)].clone();
            let member = w.council_options()[0].choice.clone();
            view.update(cx, |v, _| {
                v.members = vec![member];
                v.ask = |_, _, _, data, _, _| Ok(data.to_owned());
            });
            view
        });
        cx.run_until_parked();
        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_keystrokes("ctrl-enter");
        cx.run_until_parked();
        view.read_with(cx, |v, _| {
            assert_eq!(v.scope, Some(ReviewScope::Latest));
            assert!(!v.latest_local && v.branch_local);
            assert!(v.replies[0].text.contains("Review scope: Latest commit"));
            assert!(v.replies[0].text.contains("+committed change"));
        });
    }

    #[gpui_kit::test]
    fn council_review_keeps_successes_retries_failures_and_sends_to_current_thread(cx: &mut TestAppContext) {
        let (window, workspace, _, root) = super::super::tests::open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        assert!(std::process::Command::new("git").current_dir(&root).args(["init", "-q"]).status().unwrap().success());
        std::fs::write(root.join("new.rs"), "local change\n").unwrap();
        let thread = workspace.update_in(cx, |w, window, cx| {
            let project = w.active_project().unwrap().id.clone();
            w.scripted = Some(vec![]);
            w.new_thread(&project, window, cx);
            w.active_thread().unwrap()
        });
        thread.update_in(cx, |t, window, cx| {
            t.set_prompt("/council-review", window, cx);
            t.submit(window, cx);
        });
        cx.run_until_parked();
        let (view, choices) = workspace.read_with(cx, |w, _| {
            let view = w.councils.values().next().unwrap().clone();
            let choices = w.council_options().into_iter().map(|o| o.choice).collect::<Vec<_>>();
            (view, choices)
        });
        view.update(cx, |v, _| {
            v.members = choices;
            v.ask = |kind, target, _, data, _, _| {
                assert_eq!(kind, crate::council::Kind::Review);
                assert!(data.contains("+local change"));
                let helper::Target::Claude { model, .. } = target else { panic!() };
                anyhow::ensure!(model != "haiku", "provider failed");
                Ok(format!("finding-{model}"))
            };
        });
        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_keystrokes("ctrl-enter");
        cx.run_until_parked();
        cx.update(|window, cx| window.render_frame(cx));
        let failed = view.update(cx, |v, cx| {
            let failed = v.replies.iter().position(|r| matches!(r.answer, Answer::Failed(_))).unwrap();
            v.tab = failed;
            cx.notify();
            failed
        });
        cx.update(|window, cx| window.render_frame(cx));
        view.update(cx, |v, cx| {
            v.ask = |_, _, _, _, _, _| Ok("finding-retried".into());
            v.start(failed, cx);
        });
        cx.run_until_parked();
        view.update_in(cx, |v, window, cx| {
            assert!(v.replies.iter().all(|r| matches!(r.answer, Answer::Ready)));
            v.send(window, cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |w, cx| {
            assert_eq!(w.active_thread().unwrap(), thread);
            let sent = thread.read(cx).recent_requests(1).join("");
            assert!(
                sent.contains("finding-opus") && sent.contains("finding-sonnet") && sent.contains("finding-retried")
            );
            assert!(sent.contains("wait for my answer before editing"));
            assert!(sent.contains("Review scope: Uncommitted"));
            assert!(!sent.contains("provider failed"));
        });
    }

    #[gpui_kit::test]
    fn council_offers_codex_cli_without_adapter_for_members_but_not_new_thread_builder(cx: &mut TestAppContext) {
        use crate::{agent::AgentKind, council::Kind};
        fn cli_only() -> super::InstalledTools {
            super::InstalledTools { codex_acp: false, codex_cli: true, agy: false }
        }
        let (window, workspace, _, _root) = super::super::tests::open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let view = workspace.update_in(cx, |w, window, cx| {
            w.detect_tools = cli_only;
            w.refresh_tools(cx);
            w.load_codex_cli_models(cx);
            let id = w.active.clone().unwrap();
            w.open_council(&id, Kind::Plan, "add metrics", window, cx);
            w.councils[&(id, Kind::Plan)].clone()
        });
        let codex_choice = workspace.read_with(cx, |w, _| {
            assert!(
                !w.council_builder_options().iter().any(|o| o.choice.agent == AgentKind::Codex),
                "builder threads require codex-acp"
            );
            let option = w
                .council_options()
                .into_iter()
                .find(|o| o.choice.agent == AgentKind::Codex)
                .expect("Codex CLI alone is offered as a council member");
            assert_eq!(option.choice.model, "default");
            assert_eq!(super::label(&option), "Codex · Default");
            option.choice
        });
        view.update(cx, |v, cx| {
            v.members = vec![codex_choice.clone()];
            v.ask = |_, target, _, _, _, _| {
                assert_eq!(*target, helper::Target::Codex { model: "default".into() });
                Ok("codex cli plan".into())
            };
            v.run(cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |v, _| {
            assert_eq!(v.replies.len(), 1);
            assert_eq!(v.replies[0].label, "Codex · Default");
            assert_eq!(v.replies[0].text, "codex cli plan");
        });
    }
}
