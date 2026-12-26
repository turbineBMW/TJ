//! Project commands, selective local commits and a separate, explicit GitHub publication step.
use super::Workspace;
use crate::{
    changes,
    delivery::{self, Commands, Job, Snapshot},
    github::Destination,
    helper,
    terminal::{TerminalExited, TerminalView},
};
use gpui_kit::{
    assets::IconName,
    base::{h_flex, v_flex},
    component::{
        ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _,
        button::{Button, ButtonVariants as _},
        input::{Input, InputState, Textarea, TextareaState},
    },
    prelude::FluentBuilder as _,
    *,
};
use std::{collections::BTreeSet, path::PathBuf};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Page {
    Commands,
    Commit,
    PullRequest,
}

impl Workspace {
    /// The project's commands. A linked worktree without its own uses its main checkout's, and the
    /// worktree commands are always the repository's.
    pub(super) fn commands(&self, id: &str) -> Commands {
        let own = self.state.commands.get(id);
        let main = self.main_checkout_id(id).and_then(|main| self.state.commands.get(&main));
        let mut commands = own
            .or(main)
            .cloned()
            .unwrap_or_else(|| self.state.project(id).map(|p| Commands::suggested(&p.path)).unwrap_or_default());
        if let Some(main) = main {
            commands.worktree_create = main.worktree_create.clone();
            commands.worktree_remove = main.worktree_remove.clone();
        }
        commands
    }

    pub(super) fn save_project_commands(&mut self, id: &str, commands: Commands) {
        if let Some(main) = self.main_checkout_id(id).filter(|main| main != id) {
            let mut shared = self.commands(&main);
            shared.worktree_create = commands.worktree_create.clone();
            shared.worktree_remove = commands.worktree_remove.clone();
            self.state.commands.insert(main, shared);
        }
        self.state.commands.insert(id.to_string(), commands);
        self.save();
    }

    pub(super) fn project_job(&mut self, job: Job, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.active_project_id() else { return };
        if let Some(script) = self.commands(&id).script(job) {
            if let Some(panes) = self.project_panes(&id, None, window, cx) {
                panes.update(cx, |p, cx| p.run_job(job, script, window, cx));
            }
        } else {
            self.open_project_dialog(&id, Page::Commands, window, cx);
        }
    }

    pub(super) fn project_dialog(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.active_project_id() {
            self.open_project_dialog(&id, page, window, cx);
        }
    }

    pub(super) fn open_project_dialog(&mut self, id: &str, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        let Some(project) = self.state.project(id) else { return };
        let project_name = project.name.clone();
        let root = project.path.clone();
        let login = project.github_account.clone();
        let commands = self.commands(id);
        let suggested = crate::worktree::suggested(&self.main_checkout_path(id));
        let overview = self.active_thread().map(|t| t.read(cx).overview.clone()).unwrap_or_default();
        let (agent, dir) = self.review_account(cx);
        let target =
            (!self.no_summaries).then(|| helper::target_if_allowed(helper::Job::Commit, agent, dir, cx)).flatten();
        let owner = cx.entity().downgrade();
        let view = cx.new(|cx| {
            let first = cx.new(|cx| {
                InputState::new(window, cx).default_value(if page == Page::Commands {
                    commands.run.clone()
                } else {
                    String::new()
                })
            });
            let second = cx.new(|cx| {
                InputState::new(window, cx).default_value(if page == Page::Commands {
                    commands.setup.clone()
                } else {
                    String::new()
                })
            });
            let body = cx.new(|cx| TextareaState::new(window, cx).auto_grow(3, 7));
            let shown = |saved: &Option<String>, found: &str| saved.clone().unwrap_or_else(|| found.to_string());
            let create = shown(&commands.worktree_create, &suggested.0);
            let remove = shown(&commands.worktree_remove, &suggested.1);
            let worktree = [create, remove].map(|command| {
                cx.new(|cx| InputState::new(window, cx).placeholder("Blank uses plain Git").default_value(command))
            });
            if page == Page::Commands {
                body.update(cx, |b, cx| b.set_value(commands.checks.clone(), window, cx));
            }
            PublishView {
                owner,
                id: id.into(),
                root,
                login,
                commands,
                overview,
                target,
                page,
                first,
                second,
                body,
                worktree,
                suggested,
                snapshot: None,
                selected: BTreeSet::new(),
                cursor: 0,
                scroll: ScrollHandle::new(),
                destination: None,
                busy: None,
                note: String::new(),
                error: None,
                terminal: None,
                passed: false,
                focus: cx.focus_handle(),
                subscription: None,
                committed: false,
                writing: false,
            }
        });
        let shown = view.clone();
        window.open_dialog(cx, move |dialog, window, cx| {
            let state = shown.read(cx);
            let name = match state.page {
                Page::Commit => "Commit changes",
                Page::Commands => "Project commands",
                Page::PullRequest => "Create pull request",
            };
            let title = SharedString::from(format!("{name} · {project_name}"));
            let busy = state.locked();
            dialog
                .w((window.viewport_size().width * 0.9).min(px(680.)))
                .title(title)
                .overlay_closable(false)
                .keyboard(!busy)
                .close_button(!busy)
                .on_ok(|_, _, _| false)
                .child(shown.clone())
        });
        view.update(cx, |v, cx| {
            window.focus(&v.focus, cx);
            match page {
                Page::Commands => v.first.update(cx, |i, cx| i.focus(window, cx)),
                Page::Commit => v.reload(window, cx),
                Page::PullRequest => v.prepare_pr(window, cx),
            }
        });
    }
}

struct PublishView {
    owner: WeakEntity<Workspace>,
    id: String,
    root: PathBuf,
    login: Option<String>,
    commands: Commands,
    overview: crate::overview::Overview,
    target: Option<helper::Target>,
    page: Page,
    first: Entity<InputState>,
    second: Entity<InputState>,
    body: Entity<TextareaState>,
    /// The commands that make and remove a worktree, and what was suggested for them.
    worktree: [Entity<InputState>; 2],
    suggested: (String, String),
    snapshot: Option<Snapshot>,
    selected: BTreeSet<usize>,
    cursor: usize,
    scroll: ScrollHandle,
    destination: Option<Destination>,
    busy: Option<&'static str>,
    note: String,
    error: Option<String>,
    terminal: Option<Entity<TerminalView>>,
    passed: bool,
    focus: FocusHandle,
    subscription: Option<Subscription>,
    committed: bool,
    writing: bool,
}

impl PublishView {
    fn locked(&self) -> bool {
        self.writing || (self.busy.is_some() && self.subscription.is_some())
    }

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
        self.subscription = None;
        self.busy = Some(label);
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx.background_executor().spawn(async move { run() }).await;
            let _ = this.update_in(cx, |v: &mut Self, window, cx| {
                v.busy = None;
                v.writing = false;
                match result {
                    Ok(value) => done(v, value, window, cx),
                    Err(err) => v.error = Some(format!("{err:#}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let root = self.root.clone();
        self.passed = false;
        self.terminal = None;
        self.note.clear();
        self.task(
            "Reading changes…",
            window,
            cx,
            move || Snapshot::read(&root),
            |v, s, window, cx| {
                v.body.update(cx, |i, cx| i.focus(window, cx));
                let before = v.snapshot.take();
                let keep = before.as_ref().map(|prev| {
                    v.selected
                        .iter()
                        .filter_map(|i| prev.entries.get(*i))
                        .map(|e| e.path.as_str())
                        .collect::<BTreeSet<_>>()
                });
                v.selected = s
                    .entries
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| keep.as_ref().map_or(e.status != "??", |k| k.contains(e.path.as_str())))
                    .map(|(i, _)| i)
                    .collect();
                v.cursor = 0;
                v.snapshot = Some(s);
            },
        );
    }

    fn prepare_pr(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (root, login) = (self.root.clone(), self.login.clone());
        self.task(
            "Checking GitHub account…",
            window,
            cx,
            move || Ok((Destination::load(&root, login)?, delivery::last_subject(&root)?)),
            |v, (dest, title), window, cx| {
                let branch = if dest.base == dest.head.branch {
                    delivery::branch_name(&title)
                } else {
                    dest.head.branch.clone()
                };
                v.first.update(cx, |i, cx| i.set_value(branch, window, cx));
                v.second.update(cx, |i, cx| i.set_value(title, window, cx));
                let mut body = Vec::new();
                if let Some(goal) = &v.overview.goal {
                    body.push(format!("## Goal\n\n{goal}"));
                }
                if let Some(now) = &v.overview.now {
                    body.push(format!("## Changes\n\n{now}"));
                }
                for task in &v.overview.tasks {
                    if task.done {
                        body.push(format!("- {}", task.text));
                    }
                }
                if v.passed {
                    body.push("## Checks\n\nProject checks passed locally.".into());
                }
                v.body.update(cx, |i, cx| i.set_value(body.join("\n\n"), window, cx));
                v.destination = Some(dest);
                v.page = Page::PullRequest;
                v.second.update(cx, |i, cx| i.focus(window, cx));
                v.terminal = None;
            },
        );
    }

    fn draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(s), Some(target)) = (&self.snapshot, self.target.clone()) else { return };
        if self.selected.is_empty() {
            return;
        }
        let paths: BTreeSet<_> = self.selected.iter().map(|i| s.entries[*i].path.clone()).collect();
        let mut input = format!(
            "Goal: {}\nCurrent work: {}\n",
            self.overview.goal.as_deref().unwrap_or(""),
            self.overview.now.as_deref().unwrap_or("")
        );
        for path in &paths {
            input.push_str(&format!("Selected: {path}\n"));
        }
        if let Some(w) = self.owner.upgrade()
            && let Some(changes) = w.read(cx).changes.get(&self.id)
        {
            let model = changes.read(cx);
            for f in &model.changes.files {
                if paths.contains(&f.path)
                    && let Some(summary) = model.summary(f)
                {
                    input.push_str(&format!("{}: {summary}\n", f.path));
                }
            }
        }
        let root = self.root.clone();
        let snapshot = s.clone();
        let original = self.body.read(cx).value().to_string();
        self.task(
            "Drafting subject…",
            window,
            cx,
            move || {
                let changes = changes::collect(&root)?;
                let files: Vec<_> = changes.files.iter().filter(|f| paths.contains(&f.path)).collect();
                anyhow::ensure!(Snapshot::read(&root)? == snapshot, "Files changed. Reload before drafting.");
                input.push_str(&changes::summary_prompt(&[], &files));
                changes::draft_message(&target, &root, &input)
            },
            move |v, text, window, cx| {
                if v.body.read(cx).value() != original {
                    v.note = format!("Suggested subject · {text}");
                    return;
                }
                let rest = original.split_once('\n').map(|(_, r)| format!("\n{r}")).unwrap_or_default();
                v.body.update(cx, |i, cx| i.set_value(format!("{text}{rest}"), window, cx));
            },
        );
    }

    fn checks(&mut self, script: String, window: &mut Window, cx: &mut Context<Self>) {
        self.error = None;
        self.note.clear();
        self.passed = false;
        match TerminalView::spawn_command(Some(self.root.clone()), delivery::shell(script), window, cx) {
            Err(e) => self.error = Some(format!("{e:#}")),
            Ok(term) => {
                self.busy = Some("Running checks… Ctrl+C interrupts");
                self.subscription = Some(cx.subscribe(&term, |v, t, _: &TerminalExited, cx| {
                    v.busy = None;
                    v.passed = t.read(cx).exit_status().is_some_and(|s| s.success());
                    if v.passed {
                        v.note = "Checks passed. Review the selection before committing.".into();
                    } else {
                        v.error = Some("Checks failed. No commit was made.".into());
                    }
                    cx.notify();
                }));
                self.terminal = Some(term);
            }
        }
        cx.notify();
    }

    fn send_failure(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.passed || self.busy.is_some() {
            return;
        }
        let Some(t) = &self.terminal else { return };
        let text = crate::terminal::agent_quote(&t.read(cx).job_output(), Some(&self.root)).1;
        window.close_dialog(cx);
        let _ = self.owner.update(cx, |w, cx| {
            w.quote_to_agent(&self.id, IconName::SquareTerminal, "Failed checks".into(), text, window, cx)
        });
    }

    /// The worktree command as typed; `None` while it's still only the suggestion, so that keeps
    /// following the repository.
    fn worktree_command(&self, ix: usize, cx: &App) -> Option<String> {
        let typed = self.worktree[ix].read(cx).value().trim().to_string();
        let (saved, suggested) = if ix == 0 {
            (&self.commands.worktree_create, &self.suggested.0)
        } else {
            (&self.commands.worktree_remove, &self.suggested.1)
        };
        (saved.is_some() || typed != *suggested).then_some(typed)
    }

    fn save_commands(&mut self, job: Option<Job>, window: &mut Window, cx: &mut Context<Self>) {
        let commands = Commands {
            run: self.first.read(cx).value().trim().into(),
            setup: self.second.read(cx).value().trim().into(),
            checks: self.body.read(cx).value().trim().into(),
            worktree_create: self.worktree_command(0, cx),
            worktree_remove: self.worktree_command(1, cx),
        };
        let checked = [&commands.worktree_create, &commands.worktree_remove]
            .into_iter()
            .try_for_each(|c| crate::worktree::check_command(c.as_deref().unwrap_or_default()));
        if let Err(err) = checked {
            self.error = Some(err.to_string());
            cx.notify();
            return;
        }
        if let Some(job) = job
            && commands.script(job).is_none()
        {
            self.error = Some(format!("Enter a {} command first.", job.name()));
            cx.notify();
            return;
        }
        let _ = self.owner.update(cx, |w, cx| {
            w.save_project_commands(&self.id, commands);
            window.close_dialog(cx);
            if let Some(job) = job {
                if w.active_project_id().as_ref() != Some(&self.id) {
                    w.focus_project_agent(&self.id, window, cx);
                }
                w.project_job(job, window, cx);
            }
        });
    }

    fn primary(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        match self.page {
            Page::Commands => self.save_commands(None, window, cx),
            Page::Commit if self.committed => self.prepare_pr(window, cx),
            Page::Commit => {
                let Some(snapshot) = self.snapshot.clone() else {
                    self.reload(window, cx);
                    return;
                };
                if self.selected.is_empty() {
                    return;
                }
                if !self.passed
                    && let Some(script) = self.commands.script(Job::Checks)
                {
                    self.checks(script, window, cx);
                    return;
                }
                let selected: Vec<_> = self.selected.iter().copied().collect();
                let message = self.body.read(cx).value().to_string();
                let branch = self.first.read(cx).value().trim().to_owned();
                let root = self.root.clone();
                self.writing = true;
                self.task(
                    "Committing…",
                    window,
                    cx,
                    move || snapshot.commit(&root, &selected, &message, &branch),
                    |v, sha, window, cx| {
                        window.focus(&v.focus, cx);
                        v.committed = true;
                        v.terminal = None;
                        v.note = format!("Committed {sha} locally.");
                        let _ = v.owner.update(cx, |w, cx| {
                            if let Some(c) = w.changes.get(&v.id) {
                                c.update(cx, |c, cx| c.refresh(cx));
                            }
                            w.refresh_menus(cx);
                        });
                    },
                );
            }
            Page::PullRequest => {
                let Some(dest) = self.destination.clone() else {
                    self.prepare_pr(window, cx);
                    return;
                };
                let branch = self.first.read(cx).value().trim().to_owned();
                let title = self.second.read(cx).value().to_string();
                let body = self.body.read(cx).value().to_string();
                let root = self.root.clone();
                self.writing = true;
                self.task(
                    "Pushing and creating PR…",
                    window,
                    cx,
                    move || dest.publish(&root, &branch, &title, &body),
                    |v, number, window, cx| {
                        window.close_dialog(cx);
                        let _ = v.owner.update(cx, |w, cx| {
                            w.open_github(window, cx);
                            if let Some(g) = w.githubs.get(&v.id) {
                                g.update(cx, |g, cx| g.show_created(number, cx));
                            }
                            w.refresh_menus(cx);
                        });
                    },
                );
            }
        }
    }
}

impl PublishView {
    fn toggle(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.busy.is_some() || self.snapshot.as_ref().is_none_or(|s| index >= s.entries.len()) {
            return;
        }
        self.cursor = index;
        if !self.selected.remove(&index) {
            self.selected.insert(index);
        }
        cx.notify();
    }

    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let k = &event.keystroke;
        if self.busy.is_some()
            && k.modifiers.control
            && k.key == "c"
            && let Some(term) = &self.terminal
            && !term.read(cx).job_finished()
        {
            term.read(cx).type_text("\x03");
            cx.stop_propagation();
            return;
        }
        if !k.modifiers.alt || k.modifiers.control || k.modifiers.platform || self.busy.is_some() {
            return;
        }
        // A held shortcut must never advance through checks, commit and publication.
        if event.is_held && !matches!(k.key.as_str(), "up" | "down") {
            cx.stop_propagation();
            return;
        }
        match k.key.as_str() {
            "1" => self.first.update(cx, |i, cx| i.focus(window, cx)),
            "2" if self.page != Page::Commit => self.second.update(cx, |i, cx| i.focus(window, cx)),
            "3" => self.body.update(cx, |i, cx| i.focus(window, cx)),
            "4" if self.page == Page::Commands => self.worktree[0].update(cx, |i, cx| i.focus(window, cx)),
            "5" if self.page == Page::Commands => self.worktree[1].update(cx, |i, cx| i.focus(window, cx)),
            "enter" => self.primary(window, cx),
            "r" if self.page == Page::Commands => self.save_commands(Some(Job::Run), window, cx),
            "b" if self.page == Page::Commands => self.save_commands(Some(Job::Checks), window, cx),
            "s" if self.page == Page::Commands => self.save_commands(Some(Job::Setup), window, cx),
            key if self.page == Page::Commit && !self.committed => match key {
                "r" => self.reload(window, cx),
                "d" => self.draft(window, cx),
                "a" => self.send_failure(window, cx),
                "up" | "down" => {
                    let len = self.snapshot.as_ref().map_or(0, |s| s.entries.len());
                    if len > 0 {
                        self.cursor =
                            if key == "up" { self.cursor.saturating_sub(1) } else { (self.cursor + 1).min(len - 1) };
                        self.scroll.scroll_to_item(self.cursor);
                        cx.notify();
                    }
                }
                "space" => self.toggle(self.cursor, cx),
                _ => return,
            },
            _ => return,
        }
        cx.stop_propagation();
    }
}

impl Render for PublishView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, accent, border, danger) = (theme.muted_foreground, theme.primary, theme.border, theme.danger);
        let busy = self.busy.is_some();
        let label = |s: &str| div().text_xs().text_color(muted).child(s.to_owned());
        let mut page = v_flex()
            .id("project-form")
            .track_focus(&self.focus)
            .max_h(window.viewport_size().height * 0.68)
            .overflow_y_scroll()
            .gap_2()
            .text_sm()
            .capture_key_down(cx.listener(Self::key));
        let mut disabled = busy;
        let action = match self.page {
            Page::Commands => {
                page = page
                    .child(label("Saved on this machine. Commands run in Bash from the project folder."))
                    .child(label("Run · Alt+1"))
                    .child(Input::new(&self.first))
                    .child(label("Setup · Alt+2 · Also runs in a worktree TJ makes with plain Git"))
                    .child(Input::new(&self.second))
                    .child(label("Checks · Alt+3 · One command per line, stopping at the first failure"))
                    .child(Textarea::new(&self.body))
                    .child(label(
                        "Create worktree · Alt+4 · {branch}, {name} (- for /), {base} and {path} are filled in",
                    ))
                    .child(Input::new(&self.worktree[0]))
                    .child(label("Remove worktree · Alt+5 · Runs in the main checkout, without a terminal"))
                    .child(Input::new(&self.worktree[1]))
                    .child(
                        h_flex().gap_2().children(
                            [(Job::Run, "Run · Alt+R"), (Job::Setup, "Setup · Alt+S"), (Job::Checks, "Checks · Alt+B")]
                                .map(|(job, name)| {
                                    Button::new(job.name())
                                        .small()
                                        .outline()
                                        .label(name)
                                        .tooltip("Save and run in a project terminal")
                                        .on_click(cx.listener(move |v, _, w, cx| v.save_commands(Some(job), w, cx)))
                                }),
                        ),
                    );
                "Save"
            }
            Page::Commit if self.committed => "Prepare PR",
            Page::Commit => {
                if let Some(s) = &self.snapshot {
                    disabled |= self.selected.is_empty();
                    let rows = s.entries.iter().enumerate().map(|(i, e)| {
                        let path = e.old.as_ref().map_or_else(|| e.path.clone(), |old| format!("{old} → {}", e.path));
                        h_flex()
                            .id(("commit-file", i))
                            .cursor_pointer()
                            .gap_2()
                            .px_2()
                            .py_1()
                            .when(self.cursor == i, |row| row.bg(accent.opacity(0.12)))
                            .hover(|r| r.bg(accent.opacity(0.18)))
                            .child(div().text_color(accent).child(if self.selected.contains(&i) {
                                "☑"
                            } else {
                                "☐"
                            }))
                            .child(div().w(px(26.)).text_color(muted).child(e.status.clone()))
                            .child(div().flex_1().truncate().child(path))
                            .on_click(cx.listener(move |v, _, _, cx| v.toggle(i, cx)))
                    });
                    let header = h_flex()
                        .gap_2()
                        .child(format!("{} · {} of {} files", s.head.branch, self.selected.len(), s.entries.len()))
                        .child(div().flex_1())
                        .child(
                            Button::new("reload-files")
                                .small()
                                .ghost()
                                .label("Reload · Alt+R")
                                .disabled(busy)
                                .on_click(cx.listener(|v, _, w, cx| v.reload(w, cx))),
                        );
                    let files = v_flex()
                        .id("commit-files")
                        .border_1()
                        .border_color(border)
                        .rounded_md()
                        .max_h(px(170.))
                        .overflow_y_scroll()
                        .track_scroll(&self.scroll)
                        .children(rows)
                        .when(s.entries.is_empty(), |el| el.child(div().p_2().child("No changes to commit.")));
                    let subject = h_flex()
                        .child(label("Commit message and trailers · Alt+3"))
                        .child(div().flex_1())
                        .when(self.target.is_some(), |row| {
                            row.child(
                                Button::new("generate-subject")
                                    .small()
                                    .ghost()
                                    .disabled(disabled)
                                    .label("Draft subject · Alt+D")
                                    .on_click(cx.listener(|v, _, w, cx| v.draft(w, cx))),
                            )
                        });
                    let checks = if self.commands.script(Job::Checks).is_some() {
                        self.commands.checks.as_str()
                    } else {
                        "No checks configured · Edit project commands before committing if needed."
                    };
                    page = page.child(header)
                        .child(label("Alt+↑/↓ to move · Alt+Space to toggle · Includes all staged and unstaged edits in each selected file"))
                        .child(files)
                        .child(label("New branch · Alt+1 · Leave blank to commit on the current branch"))
                        .child(Input::new(&self.first).disabled(busy))
                        .child(subject)
                        .child(Textarea::new(&self.body))
                        .child(label(checks));
                    if let Some(t) = &self.terminal {
                        page = page.child(div().h(px(165.)).bg(crate::terminal::background(cx)).child(t.clone())).when(
                            !busy && !self.passed,
                            |el| {
                                el.child(
                                    Button::new("send-failure")
                                        .small()
                                        .outline()
                                        .label("Send to thread · Alt+A")
                                        .on_click(cx.listener(|v, _, w, cx| v.send_failure(w, cx))),
                                )
                            },
                        );
                    }
                }
                if self.snapshot.is_none() {
                    "Retry"
                } else if !self.passed && self.commands.script(Job::Checks).is_some() {
                    "Run checks"
                } else {
                    "Commit"
                }
            }
            Page::PullRequest => {
                if let Some(d) = &self.destination {
                    page = page
                        .child(format!("{} · {} → {} · as {}", d.remote.slug(), &d.head.sha[..7], d.base, d.login))
                        .child(label(
                            "Only committed changes are pushed. A different branch name creates a new local branch.",
                        ))
                        .child(label(&format!("Head branch · Alt+1 · Currently on {}", d.head.branch)))
                        .child(Input::new(&self.first).disabled(busy))
                        .child(label("Title · Alt+2"))
                        .child(Input::new(&self.second).disabled(busy))
                        .child(label("Description · Alt+3 · Review the thread summary before publishing"))
                        .child(Textarea::new(&self.body).disabled(busy));
                    "Push & create PR"
                } else {
                    "Retry"
                }
            }
        };
        page.when(!self.note.is_empty(), |el| el.child(div().text_color(accent).child(self.note.clone())))
            .when_some(self.error.clone(), |el, err| el.child(div().text_color(danger).child(err)))
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(label(self.busy.unwrap_or("Esc closes"))))
                    .child(
                        Button::new("close-project-form")
                            .small()
                            .ghost()
                            .disabled(self.locked())
                            .label("Close")
                            .on_click(|_, w, cx| w.close_dialog(cx)),
                    )
                    .child(
                        Button::new("project-primary")
                            .small()
                            .primary()
                            .disabled(disabled)
                            .label(format!("{action} · Alt+Enter"))
                            .on_click(cx.listener(|v, _, w, cx| v.primary(w, cx))),
                    ),
            )
    }
}
