//! Starting a thread in a new worktree, and removing one. TJ treats every checkout as a project
//! with its own threads, panes and changes, so a worktree thread is a thread in a new checkout.
use super::Workspace;
use crate::{
    delivery::{self, Job},
    store::{self, ThreadMeta},
    thread::Draft,
    worktree::{self, Condition, Made, Progress, Request, Tree},
};
use gpui_kit::{
    base::{h_flex, v_flex},
    component::{
        ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _,
        button::{Button, ButtonVariants as _},
        input::{Input, InputEvent, InputState},
        menu::{PopupMenu, PopupMenuItem},
    },
    prelude::FluentBuilder as _,
    *,
};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

/// How often a running command's output is shown again.
const SHOW_OUTPUT: Duration = Duration::from_millis(300);
const OUTPUT_LINES: usize = 8;

impl Workspace {
    /// The main checkout of the repository a project is in: its own folder unless it's a linked
    /// worktree. Read from Git's files, so it doesn't start a process.
    pub(super) fn main_checkout_path(&self, id: &str) -> PathBuf {
        let Some(project) = self.state.project(id) else { return PathBuf::new() };
        main_checkout(&project.path)
    }

    /// The project for that main checkout, if TJ has it.
    pub(super) fn main_checkout_id(&self, id: &str) -> Option<String> {
        let main = self.main_checkout_path(id);
        self.state.projects.iter().find(|p| p.path == main).map(|p| p.id.clone())
    }

    /// A newly added linked worktree starts with its main checkout's settings.
    pub(super) fn inherit_checkout_settings(&mut self, id: &str) {
        let Some(main) = self.main_checkout_id(id).filter(|main| main != id) else { return };
        let Some(main) = self.state.project(&main).cloned() else { return };
        let Some(project) = self.state.project_mut(id) else { return };
        project.account = main.account;
        project.mode = main.mode;
        project.model = main.model;
        project.effort = main.effort;
        project.agent = main.agent;
        project.github_account = main.github_account;
        project.github_merge_method = main.github_merge_method;
        project.github_pull_after_merge = main.github_pull_after_merge;
    }

    pub(super) fn worktree_items(&self, menu: PopupMenu, id: &str, workspace: &Entity<Self>) -> PopupMenu {
        let Some(project) = self.state.project(id) else { return menu };
        if !project.path.join(".git").exists() {
            return menu;
        }
        let linked = self.main_checkout_path(id) != project.path;
        let (owner, project_id) = (workspace.clone(), id.to_string());
        let menu =
            menu.item(PopupMenuItem::new("New thread in worktree…").on_click(move |_, window, cx| {
                owner.update(cx, |w, cx| w.open_worktree_dialog(&project_id, window, cx))
            }));
        let (owner, project_id) = (workspace.clone(), id.to_string());
        menu.when(linked, |menu| {
            menu.item(PopupMenuItem::new("Remove worktree…").on_click(move |_, window, cx| {
                owner.update(cx, |w, cx| w.open_remove_worktree(&project_id, window, cx))
            }))
        })
    }

    pub(super) fn new_worktree_here(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.active_project_id() {
            self.open_worktree_dialog(&id, window, cx);
        }
    }

    pub(super) fn remove_worktree_here(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.active_project_id()
            && self.state.project(&id).is_some_and(|p| p.path != main_checkout(&p.path))
        {
            self.open_remove_worktree(&id, window, cx);
        }
    }

    /// The start screen's thread, whose draft and choices the new worktree's thread takes over.
    fn draft_thread(&self, project: &str, cx: &App) -> Option<String> {
        let id = self.active.clone().filter(|_| self.active_project_id().as_deref() == Some(project))?;
        self.threads.get(&id)?.read(cx).is_fresh().then_some(id)
    }

    pub(crate) fn open_worktree_dialog(&mut self, project: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.close_hover_overlay(cx);
        let main = self.main_checkout_path(project);
        if !main.join(".git").exists() {
            return;
        }
        let saved = self.commands(project).worktree_create;
        let command = saved.unwrap_or_else(|| worktree::suggested(&main).0);
        let source = self.draft_thread(project, cx);
        let prompt =
            source.as_ref().and_then(|id| self.threads.get(id)).map(|t| t.read(cx).prompt_text(cx)).unwrap_or_default();
        let first_line = prompt.lines().next().unwrap_or_default();
        let branch = if first_line.trim().is_empty() { String::new() } else { delivery::branch_name(first_line) };
        let owner = cx.entity().downgrade();
        let project = project.to_string();
        let view = cx.new(|cx| {
            let branch = cx.new(|cx| InputState::new(window, cx).placeholder("feat/my-change").default_value(branch));
            let base = cx.new(|cx| InputState::new(window, cx).default_value("HEAD"));
            // Enter is a key binding, which runs before the view's key handler.
            let subscriptions = [&branch, &base].map(|input| {
                cx.subscribe_in(input, window, |v: &mut NewWorktreeView, _, event, window, cx| match event {
                    InputEvent::PressEnter { .. } => v.primary(window, cx),
                    InputEvent::Change => cx.notify(),
                    _ => {}
                })
            });
            NewWorktreeView {
                owner,
                project,
                source,
                branch,
                base,
                main,
                command,
                work: Work::default(),
                made: None,
                _subscriptions: subscriptions,
            }
        });
        show(view.clone(), "New thread in a worktree", |v| v.work.running.is_some(), window, cx);
        // After opening, which takes the focus.
        view.update(cx, |v, cx| {
            v.branch.update(cx, |i, cx| i.focus(window, cx));
            v.find_base(window, cx);
        });
    }

    /// Open a thread in the checkout, with the draft and choices of the thread it was asked from.
    fn start_worktree_thread(
        &mut self,
        path: &Path,
        source: Option<&str>,
        setup: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let choices = source.and_then(|id| self.state.thread(id)).map(|(_, t)| t.clone());
        let draft = source.and_then(|id| self.threads.get(id).cloned()).filter(|t| t.read(cx).is_fresh());
        let project = self.add_project_with_defaults(path, cx);
        self.bring_back_notes(&project, cx);
        self.find_icons(cx);
        self.sync_git_watches();
        self.check_dirty(cx);
        let Some(id) = self.state.new_thread(&project) else { return };
        if let (Some(from), Some(to)) = (choices, self.state.thread_mut(&id)) {
            to.agent = from.agent;
            to.account = from.account;
            to.mode = from.mode;
            to.model = from.model;
            to.effort = from.effort;
        }
        let draft: Option<Draft> = draft.map(|t| t.update(cx, |t, cx| t.take_draft(window, cx)));
        self.open_thread(&id, window, cx);
        if let (Some(draft), Some(thread)) = (draft, self.threads.get(&id).cloned()) {
            thread.update(cx, |t, cx| t.put_draft(draft, window, cx));
        }
        if let (Some(script), Some(panes)) = (setup, self.panes.get(&project).cloned()) {
            panes.update(cx, |p, cx| p.run_job(Job::Setup, script, window, cx));
            self.focus_project_agent(&project, window, cx);
        }
    }

    fn open_remove_worktree(&mut self, project: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.close_hover_overlay(cx);
        let Some(path) = self.state.project(project).map(|p| p.path.clone()) else { return };
        let saved = self.commands(project).worktree_remove;
        let command = saved.unwrap_or_else(|| worktree::suggested(&self.main_checkout_path(project)).1);
        let owner = cx.entity().downgrade();
        let project = project.to_string();
        let view = cx.new(|cx| RemoveWorktreeView {
            owner,
            project,
            path,
            command,
            focus: cx.focus_handle(),
            work: Work::default(),
            condition: None,
            discard: false,
        });
        show(view.clone(), "Remove worktree", |v| v.work.running.is_some(), window, cx);
        view.update(cx, |v, cx| {
            window.focus(&v.focus, cx);
            v.check(window, cx);
        });
    }

    fn has_working_thread(&self, project: &str, cx: &App) -> bool {
        self.state.project(project).is_some_and(|p| {
            p.threads.iter().any(|t| self.threads.get(&t.id).is_some_and(|view| view.read(cx).is_busy()))
        })
    }

    /// The worktree is gone: its threads move, archived, to the main checkout, where they can be
    /// read and continued. An agent's session belongs to the folder it ran in, so a continued
    /// thread starts a new one from the saved conversation.
    fn worktree_removed(&mut self, id: &str, main: &Path, window: &mut Window, cx: &mut Context<Self>) {
        let ids: Vec<String> =
            self.state.project(id).map(|p| p.threads.iter().map(|t| t.id.clone()).collect()).unwrap_or_default();
        let used: Vec<bool> =
            ids.iter().map(|id| self.threads.get(id).is_none_or(|t| !t.read(cx).is_fresh())).collect();
        for id in &ids {
            self.sync_thread(id, cx);
        }
        let target = self.add_project_with_defaults(main, cx);
        let Some(gone) = self.state.remove_project(id) else { return };
        self.delete_image_copy(gone.image.clone());
        self.close_project(&gone, window, cx);
        let account = self.state.project(&target).and_then(|p| p.account.clone());
        let mut moved = Vec::new();
        for (meta, used) in gone.threads.iter().zip(used) {
            // Its agent would go on in the main checkout, and push from there.
            self.state.watches.remove(&meta.id);
            if used && self.paths.transcript(&meta.id).exists() {
                // Says so in the conversation: what's before this can't be gone back to in place.
                if let Ok(mut log) = store::TranscriptWriter::open(&self.paths.transcript(&meta.id)) {
                    let _ = log.append(&store::Record::AgentSwitch { from: meta.agent, to: meta.agent });
                }
                moved.push(moved_thread(meta, gone.account.as_ref().filter(|a| Some(*a) != account.as_ref())));
            } else {
                self.paths.delete_thread_files(&meta.id);
            }
        }
        if let Some(project) = self.state.project_mut(&target) {
            project.threads.extend(moved);
        }
        self.state.commands.remove(id);
        self.save();
        self.open_project(&target, window, cx);
        self.check_dirty(cx);
        cx.notify();
    }
}

/// Names for one line: files before folders, which are mostly build output.
fn some_of(paths: &[String]) -> String {
    const SHOWN: usize = 6;
    let (folders, files): (Vec<&str>, Vec<&str>) = paths.iter().map(String::as_str).partition(|p| p.ends_with('/'));
    let more = paths.len().saturating_sub(SHOWN);
    let shown = files.into_iter().chain(folders).take(SHOWN).collect::<Vec<_>>().join(", ");
    if more == 0 { shown } else { format!("{shown} and {more} more") }
}

/// A used thread, as the main checkout keeps it.
fn moved_thread(meta: &ThreadMeta, project_account: Option<&String>) -> ThreadMeta {
    let mut meta = meta.clone();
    meta.archived = true;
    meta.unseen = None;
    // An account that came from the removed project's default has to be the thread's own now.
    meta.account = meta.account.or_else(|| project_account.cloned());
    meta.session_id = None;
    meta.session_account = None;
    meta.resume_at = None;
    meta.handoff_from = Some(meta.agent);
    meta
}

fn main_checkout(path: &Path) -> PathBuf {
    super::resolve_git_dirs(path)
        .filter(|(git_dir, common)| git_dir != common)
        .and_then(|(_, common)| {
            // Git writes a path relative to the worktree's own folder (`../..`).
            let common = common.canonicalize().ok()?;
            common.ends_with(".git").then(|| common.parent().map(Path::to_path_buf))?
        })
        .unwrap_or_else(|| path.to_path_buf())
}

fn show<V: Render>(
    view: Entity<V>,
    title: &'static str,
    busy: fn(&V) -> bool,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    window.open_dialog(cx, move |dialog, window, cx| {
        let busy = busy(view.read(cx));
        dialog
            .w((window.viewport_size().width * 0.9).min(px(600.)))
            .title(title)
            .overlay_closable(false)
            .keyboard(!busy)
            .close_button(!busy)
            .on_ok(|_, _, _| false)
            .child(view.clone())
    });
}

/// A dialog's background work: what's running, what it printed and how it failed.
#[derive(Default)]
struct Work {
    running: Option<(&'static str, Progress)>,
    output: String,
    error: Option<String>,
}

impl Work {
    fn start(&mut self, label: &'static str) -> Progress {
        let progress = Progress::default();
        self.running = Some((label, progress.clone()));
        self.error = None;
        progress
    }

    fn finish(&mut self) {
        if let Some((_, progress)) = self.running.take() {
            self.output = progress.tail();
        }
    }

    fn stop(&self) {
        if let Some((_, progress)) = &self.running {
            progress.stop();
        }
    }

    fn render(&self, cx: &App) -> Div {
        let theme = cx.theme();
        let output = match &self.running {
            Some((_, progress)) => progress.tail(),
            None if self.error.is_some() => self.output.clone(),
            None => String::new(),
        };
        let lines: Vec<&str> = output.lines().filter(|l| !l.trim().is_empty()).collect();
        let shown = lines[lines.len().saturating_sub(OUTPUT_LINES)..].join("\n");
        v_flex()
            .gap_2()
            .when(!shown.is_empty(), |el| {
                el.child(
                    div()
                        .p_2()
                        .rounded_md()
                        .bg(theme.muted)
                        .font_family(theme.mono_font_family.clone())
                        .text_xs()
                        .child(shown),
                )
            })
            .when_some(self.error.clone(), |el, err| el.child(div().text_color(theme.danger).child(err)))
    }
}

/// Run `job` in the background for a dialog, showing its output as it comes.
fn run_in_dialog<V: Render, T: Send + 'static>(
    window: &mut Window,
    cx: &mut Context<V>,
    job: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(&mut V, T, &mut Window, &mut Context<V>) + 'static,
) {
    let task = cx.background_executor().spawn(async move { job() });
    cx.spawn_in(window, async move |this, cx| {
        let result = task.await;
        let _ = this.update_in(cx, |v, window, cx| {
            done(v, result, window, cx);
            cx.notify();
        });
    })
    .detach();
    cx.notify();
}

fn show_output<V: Render>(running: fn(&V) -> bool, cx: &mut Context<V>) {
    cx.spawn(async move |this, cx| {
        loop {
            cx.background_executor().timer(SHOW_OUTPUT).await;
            let going = this.update(cx, |v, cx| {
                cx.notify();
                running(v)
            });
            if !going.unwrap_or(false) {
                break;
            }
        }
    })
    .detach();
}

fn footer(hint: &str, stop: Option<Button>, primary: Button, cx: &App) -> Div {
    h_flex()
        .gap_2()
        .child(div().flex_1().text_xs().text_color(cx.theme().muted_foreground).child(hint.to_string()))
        .child(stop.unwrap_or_else(|| {
            Button::new("worktree-close").small().ghost().label("Close").on_click(|_, w, cx| w.close_dialog(cx))
        }))
        .child(primary)
}

fn describe(command: &str) -> String {
    if command.trim().is_empty() { "Plain Git".into() } else { format!("Runs {command}") }
}

struct NewWorktreeView {
    owner: WeakEntity<Workspace>,
    project: String,
    source: Option<String>,
    main: PathBuf,
    command: String,
    branch: Entity<InputState>,
    base: Entity<InputState>,
    work: Work,
    /// The checkout a command made before it failed, which can still be opened.
    made: Option<Tree>,
    _subscriptions: [Subscription; 2],
}

impl NewWorktreeView {
    fn find_base(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let main = self.main.clone();
        run_in_dialog(
            window,
            cx,
            move || worktree::default_base(&main),
            |v, base, window, cx| {
                // Unless the user got there first.
                if v.base.read(cx).value() == "HEAD" {
                    v.base.update(cx, |i, cx| i.set_value(base, window, cx));
                }
            },
        );
    }

    fn primary(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.work.running.is_some() {
            return;
        }
        if let Some(tree) = self.made.take() {
            self.open(&tree, false, window, cx);
            return;
        }
        let request = Request {
            main: self.main.clone(),
            branch: self.branch.read(cx).value().trim().to_string(),
            base: self.base.read(cx).value().trim().to_string(),
            command: self.command.clone(),
        };
        if let Err(err) =
            worktree::check_branch(&request.branch).and_then(|_| worktree::check_command(&request.command))
        {
            self.work.error = Some(err.to_string());
            cx.notify();
            return;
        }
        let progress = self.work.start("Creating the worktree…");
        show_output(|v: &Self| v.work.running.is_some(), cx);
        run_in_dialog(
            window,
            cx,
            move || worktree::create(&request, &progress),
            |v, result, window, cx| {
                v.work.finish();
                match result {
                    Ok(Made { tree: Some(tree), error: None, existed }) => v.open(&tree, !existed, window, cx),
                    Ok(Made { tree, error, .. }) => {
                        v.work.error = error;
                        v.made = tree;
                    }
                    Err(err) => v.work.error = Some(format!("{err:#}")),
                }
            },
        );
    }

    fn open(&mut self, tree: &Tree, new: bool, window: &mut Window, cx: &mut Context<Self>) {
        let _ = self.owner.update(cx, |w, cx| {
            // A project's own command sets the checkout up itself.
            let setup =
                (new && self.command.trim().is_empty()).then(|| w.commands(&self.project).script(Job::Setup)).flatten();
            window.close_dialog(cx);
            w.start_worktree_thread(&tree.path, self.source.as_deref(), setup, window, cx);
        });
    }

    fn edit_commands(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let _ = self.owner.update(cx, |w, cx| {
            window.close_dialog(cx);
            w.open_project_dialog(&self.project, super::ProjectPage::Commands, window, cx);
        });
    }

    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let k = &event.keystroke;
        if !k.modifiers.alt || k.modifiers.control || k.modifiers.platform || event.is_held {
            return;
        }
        match k.key.as_str() {
            "s" => self.work.stop(),
            _ if self.work.running.is_some() => {}
            "enter" => self.primary(window, cx),
            "1" => self.branch.update(cx, |i, cx| i.focus(window, cx)),
            "2" => self.base.update(cx, |i, cx| i.focus(window, cx)),
            "e" => self.edit_commands(window, cx),
            _ => return,
        }
        cx.stop_propagation();
    }
}

impl Render for NewWorktreeView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let label = |s: &str| div().text_xs().text_color(muted).child(s.to_owned());
        let running = self.work.running.is_some();
        let plain = self.command.trim().is_empty();
        let uses_base = plain || self.command.contains("{base}") || self.command.contains("TJ_WORKTREE_BASE");
        let branch = self.branch.read(cx).value().trim().to_string();
        let place = if plain && !branch.is_empty() {
            let path = worktree::default_path(&self.main, &branch);
            format!("Plain Git, in {}", super::display_path(&path, &store::home_dir()))
        } else {
            describe(&self.command)
        };
        let hint = match &self.work.running {
            Some((label, _)) => label,
            None if self.made.is_some() => "The worktree was made before the command failed.",
            None => "Esc closes",
        };
        let stop = running.then(|| {
            Button::new("worktree-stop")
                .small()
                .outline()
                .label("Stop · Alt+S")
                .on_click(cx.listener(|v, _, _, _| v.work.stop()))
        });
        let action = if self.made.is_some() { "Open it anyway" } else { "Create" };
        let primary = Button::new("worktree-create")
            .small()
            .primary()
            .disabled(running)
            .label(format!("{action} · Enter"))
            .on_click(cx.listener(|v, _, w, cx| v.primary(w, cx)));
        v_flex()
            .id("worktree-form")
            .gap_2()
            .text_sm()
            .capture_key_down(cx.listener(Self::key))
            .child(label("Branch · Alt+1 · New, or one that exists"))
            .child(Input::new(&self.branch).disabled(running))
            .when(uses_base, |el| {
                el.child(label("Start a new branch from · Alt+2 · As last fetched"))
                    .child(Input::new(&self.base).disabled(running))
            })
            .child(
                h_flex().gap_2().child(div().flex_1().min_w_0().child(label(&place))).child(
                    Button::new("worktree-commands")
                        .xsmall()
                        .ghost()
                        .disabled(running)
                        .label("Edit command · Alt+E")
                        .on_click(cx.listener(|v, _, w, cx| v.edit_commands(w, cx))),
                ),
            )
            .child(self.work.render(cx))
            .child(footer(hint, stop, primary, cx))
    }
}

struct RemoveWorktreeView {
    owner: WeakEntity<Workspace>,
    project: String,
    path: PathBuf,
    command: String,
    focus: FocusHandle,
    work: Work,
    condition: Option<Condition>,
    /// The user agreed to lose the uncommitted changes shown.
    discard: bool,
}

impl RemoveWorktreeView {
    fn check(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = self.path.clone();
        self.discard = false;
        self.condition = None;
        run_in_dialog(
            window,
            cx,
            move || worktree::condition(&path),
            |v, result, _, _| match result {
                Ok(condition) => v.condition = Some(condition),
                Err(err) => v.work.error = Some(format!("{err:#}")),
            },
        );
    }

    fn ready(&self) -> bool {
        self.work.running.is_none()
            && self.condition.as_ref().is_some_and(|condition| condition.uncommitted == 0 || self.discard)
    }

    fn primary(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.ready() {
            return;
        }
        if self.owner.read_with(cx, |w, cx| w.has_working_thread(&self.project, cx)).unwrap_or(true) {
            self.work.error = Some("A thread is still working here. Stop it first.".into());
            cx.notify();
            return;
        }
        let Some(condition) = self.condition.clone() else { return };
        let (command, discard, main) = (self.command.clone(), self.discard, condition.main.clone());
        let progress = self.work.start("Removing the worktree…");
        show_output(|v: &Self| v.work.running.is_some(), cx);
        run_in_dialog(
            window,
            cx,
            move || worktree::remove(&condition, &command, discard, &progress),
            move |v, result, window, cx| {
                v.work.finish();
                match result {
                    Ok(message) => {
                        let _ = v.owner.update(cx, |w, cx| {
                            window.close_dialog(cx);
                            w.worktree_removed(&v.project, &main, window, cx);
                            window.push_notification(message, cx);
                        });
                    }
                    Err(err) => {
                        v.work.error = Some(format!("{err:#}"));
                        v.check(window, cx);
                    }
                }
            },
        );
    }

    fn toggle_discard(&mut self, cx: &mut Context<Self>) {
        if self.work.running.is_none() && self.condition.as_ref().is_some_and(|c| c.uncommitted > 0) {
            self.discard = !self.discard;
            cx.notify();
        }
    }

    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let k = &event.keystroke;
        if !k.modifiers.alt || k.modifiers.control || k.modifiers.platform || event.is_held {
            return;
        }
        match k.key.as_str() {
            "enter" => self.primary(window, cx),
            "d" => self.toggle_discard(cx),
            "s" => self.work.stop(),
            _ => return,
        }
        cx.stop_propagation();
    }
}

impl Render for RemoveWorktreeView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, warning) = (theme.muted_foreground, theme.warning);
        let label = |s: String| div().text_xs().text_color(muted).child(s);
        let plural = |n: usize, one: &str| if n == 1 { format!("1 {one}") } else { format!("{n} {one}s") };
        let running = self.work.running.is_some();
        let mut page = v_flex()
            .id("remove-worktree-form")
            .track_focus(&self.focus)
            .gap_2()
            .text_sm()
            .capture_key_down(cx.listener(Self::key))
            .child(super::display_path(&self.path, &store::home_dir()))
            .child(label(describe(&self.command)))
            .child(label("Its threads move to the main checkout's archived threads.".into()));
        if let Some(condition) = &self.condition {
            if let Some(branch) = &condition.tree.branch {
                page = page.child(label(format!("Branch {branch}")));
            }
            if condition.unpushed > 0 {
                let commits = plural(condition.unpushed, "commit");
                page = page
                    .child(div().text_color(warning).child(format!("{commits} on this branch exist nowhere else.")));
            }
            if !condition.ignored.is_empty() {
                page = page.child(
                    div()
                        .text_color(warning)
                        .child(format!("Files Git ignores are deleted too: {}.", some_of(&condition.ignored))),
                );
            }
            if condition.uncommitted > 0 {
                let files = plural(condition.uncommitted, "uncommitted file");
                page = page.child(
                    Button::new("discard-changes")
                        .small()
                        .outline()
                        .disabled(running)
                        .label(format!("{} Discard {files} · Alt+D", if self.discard { "☑" } else { "☐" }))
                        .on_click(cx.listener(|v, _, _, cx| v.toggle_discard(cx))),
                );
            }
        }
        let hint = match &self.work.running {
            Some((label, _)) => label,
            None if self.condition.is_none() && self.work.error.is_none() => "Checking for unsaved work…",
            None => "Esc closes",
        };
        let stop = running.then(|| {
            Button::new("worktree-stop")
                .small()
                .outline()
                .label("Stop · Alt+S")
                .on_click(cx.listener(|v, _, _, _| v.work.stop()))
        });
        let primary = Button::new("worktree-remove")
            .small()
            .danger()
            .disabled(!self.ready())
            .label("Remove · Alt+Enter")
            .on_click(cx.listener(|v, _, w, cx| v.primary(w, cx)));
        page.child(self.work.render(cx)).child(footer(hint, stop, primary, cx))
    }
}

#[cfg(test)]
mod tests {
    use super::{main_checkout, moved_thread, store};
    use crate::{
        agent::AgentKind,
        store::{Paths, State},
        workspace::{Workspace, tests::open_quiet},
    };
    use gpui_kit::{Entity, TestAppContext, VisualTestContext, component::WindowExt as _, test::TestWindowExt as _};
    use std::path::{Path, PathBuf};

    fn git(root: &Path, args: &[&str]) {
        let out = std::process::Command::new("git").current_dir(root).args(args).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }

    fn open_repo(cx: &mut TestAppContext) -> (VisualTestContext, Entity<Workspace>, Paths, PathBuf) {
        let (window, workspace, paths, root) = open_quiet(cx);
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.name", "Test"],
            &["config", "user.email", "test@example.com"],
            &["config", "commit.gpgsign", "false"],
            &["commit", "-q", "--allow-empty", "-m", "initial"],
        ] {
            git(&root, args);
        }
        let mut cx = VisualTestContext::from_window(window, cx);
        cx.update(|window, cx| window.render_frame(cx));
        (cx, workspace, paths, root)
    }

    /// Press a key and let the dialog's background work finish.
    fn press(cx: &mut VisualTestContext, keys: &str) {
        cx.simulate_keystrokes(keys);
        cx.run_until_parked();
        cx.update(|window, cx| window.render_frame(cx));
        cx.run_until_parked();
    }

    fn active_path(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> PathBuf {
        workspace.read_with(cx, |w, _| w.active_project().unwrap().path.clone())
    }

    #[gpui_kit::test]
    fn a_draft_moves_to_a_thread_in_a_new_worktree_from_the_keyboard(cx: &mut TestAppContext) {
        let (mut cx, workspace, _, root) = open_repo(cx);
        let cx = &mut cx;
        let main = workspace.read_with(cx, |w, _| w.active_project_id().unwrap());
        workspace.update_in(cx, |w, window, cx| {
            let project = w.state.project_mut(&main).unwrap();
            project.model = Some("opus".into());
            project.github_account = Some("someone".into());
            let thread = w.active_thread().unwrap();
            thread.update(cx, |t, cx| t.set_prompt("Fix the flaky test", window, cx));
        });
        press(cx, "ctrl-alt-w");
        assert!(cx.update(|window, cx| window.has_active_dialog(cx)));
        press(cx, "enter");
        assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));

        let tree = root.with_file_name(".wt").join("demo-project-tj-fix-the-flaky-test");
        assert_eq!(active_path(&workspace, cx), tree.canonicalize().unwrap());
        workspace.read_with(cx, |w, cx| {
            let project = w.active_project().unwrap();
            assert_eq!(project.model.as_deref(), Some("opus"));
            assert_eq!(project.github_account.as_deref(), Some("someone"));
            assert_eq!(w.active_thread().unwrap().read(cx).prompt_text(cx), "Fix the flaky test");
            let left = w.state.project(&main).unwrap().threads[0].id.clone();
            assert_eq!(w.threads[&left].read(cx).prompt_text(cx), "", "the draft moved, it wasn't copied");
            assert_eq!(w.sidebar_groups().len(), 1);
        });
        assert_eq!(main_checkout(&tree), root.canonicalize().unwrap());
    }

    #[gpui_kit::test]
    fn a_projects_own_scripts_make_and_remove_the_worktree(cx: &mut TestAppContext) {
        let (mut cx, workspace, paths, root) = open_repo(cx);
        let cx = &mut cx;
        std::fs::create_dir(root.join("developer_scripts")).unwrap();
        std::fs::write(
            root.join("developer_scripts/create-worktree.sh"),
            r#"set -e
dir="../Site-${1//\//-}"
git worktree add -q "$dir" -b "$1"
touch "$dir/env"
git -C "$dir" add env
git -C "$dir" commit -qm env
"#,
        )
        .unwrap();
        std::fs::write(
            root.join("developer_scripts/destroy-worktree.sh"),
            r#"case "$1" in --yes) ;; *) exit 1 ;; esac
git worktree remove --force "../Site-${2//\//-}"
"#,
        )
        .unwrap();
        let main = workspace.read_with(cx, |w, _| w.active_project_id().unwrap());
        press(cx, "ctrl-alt-w");
        cx.simulate_input("fix/bug");
        press(cx, "enter");
        let tree = root.with_file_name("Site-fix-bug").canonicalize().unwrap();
        assert_eq!(active_path(&workspace, cx), tree);

        // A conversation in it, whose session belongs to the folder about to go.
        let thread = workspace.update(cx, |w, _| w.active.clone().unwrap());
        let transcript = paths.transcript(&thread);
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(&transcript, "{\"kind\":\"prompt\",\"text\":\"hello\"}\n").unwrap();
        workspace.update_in(cx, |w, window, cx| {
            w.threads.remove(&thread);
            w.agents.clear();
            w.panes.clear();
            w.state.thread_mut(&thread).unwrap().session_id = Some("session".into());
            w.open_thread(&thread, window, cx);
        });
        std::fs::write(tree.join("unsaved"), "work").unwrap();
        press(cx, "ctrl-alt-x");
        press(cx, "alt-enter");
        assert!(tree.exists(), "uncommitted work needs a yes of its own");
        press(cx, "alt-d");
        press(cx, "alt-enter");
        assert!(!tree.exists());
        assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));

        assert_eq!(active_path(&workspace, cx), root.canonicalize().unwrap());
        let state = State::load(&paths).unwrap();
        assert_eq!(state.projects.len(), 1);
        let moved = state.project(&main).unwrap().threads.iter().find(|t| t.id == thread).unwrap();
        assert!(moved.archived && moved.session_id.is_none());
        assert_eq!(moved.handoff_from, Some(AgentKind::Claude));
        assert!(transcript.exists());
        // Reopened, it carries the conversation to a new session.
        workspace.update_in(cx, |w, window, cx| {
            w.open_thread(&thread, window, cx);
            assert!(w.threads[&thread].read(cx).has_pending_handoff());
        });
    }

    #[gpui_kit::test]
    fn a_failed_command_keeps_the_dialog_open_and_the_draft_in_place(cx: &mut TestAppContext) {
        let (mut cx, workspace, _, root) = open_repo(cx);
        let cx = &mut cx;
        let main = workspace.read_with(cx, |w, _| w.active_project_id().unwrap());
        workspace.update_in(cx, |w, window, cx| {
            let commands = crate::delivery::Commands {
                worktree_create: Some("echo no database; exit 3 # {branch}".into()),
                ..Default::default()
            };
            w.state.commands.insert(main.clone(), commands);
            w.active_thread().unwrap().update(cx, |t, cx| t.set_prompt("Keep me", window, cx));
        });
        press(cx, "ctrl-alt-w");
        press(cx, "enter");
        assert!(cx.update(|window, cx| window.has_active_dialog(cx)));
        assert_eq!(active_path(&workspace, cx), root.canonicalize().unwrap());
        workspace.read_with(cx, |w, cx| {
            assert_eq!(w.active_thread().unwrap().read(cx).prompt_text(cx), "Keep me");
        });
    }

    #[gpui_kit::test]
    fn worktrees_share_the_repositorys_commands(cx: &mut TestAppContext) {
        let (mut cx, workspace, _, _) = open_repo(cx);
        let cx = &mut cx;
        let main = workspace.read_with(cx, |w, _| w.active_project_id().unwrap());
        workspace.update(cx, |w, _| {
            let commands = crate::delivery::Commands {
                run: "make run".into(),
                worktree_create: Some("make tree-{name}".into()),
                ..Default::default()
            };
            w.save_project_commands(&main, commands);
        });
        workspace.update(cx, |w, _| {
            w.state.commands.get_mut(&main).unwrap().worktree_create = Some(String::new());
        });
        press(cx, "ctrl-alt-w");
        cx.simulate_input("side");
        press(cx, "enter");
        workspace.update(cx, |w, _| {
            let side = w.active_project_id().unwrap();
            assert_ne!(side, main);
            let mut commands = w.commands(&side);
            assert_eq!(commands.run, "make run");
            commands.run = "make side".into();
            commands.worktree_create = Some("other {branch}".into());
            w.save_project_commands(&side, commands);
            assert_eq!(w.commands(&main).run, "make run");
            assert_eq!(w.commands(&main).worktree_create.as_deref(), Some("other {branch}"));
        });
    }

    #[test]
    fn a_moved_thread_is_archived_and_continues_from_its_transcript() {
        let mut state = store::State::default();
        let dir = tempfile::tempdir().unwrap();
        let project = state.add_project(dir.path()).id.clone();
        let id = state.new_thread(&project).unwrap();
        let mut meta = state.thread(&id).unwrap().1.clone();
        meta.session_id = Some("session".into());
        let moved = moved_thread(&meta, Some(&"work".to_string()));
        assert!(moved.archived && moved.session_id.is_none());
        assert_eq!(moved.handoff_from, Some(AgentKind::Claude));
        assert_eq!(moved.account.as_deref(), Some("work"));
        // One still pending from another agent is told the whole conversation just the same.
        meta.handoff_from = Some(AgentKind::Codex);
        assert_eq!(moved_thread(&meta, None).handoff_from, Some(AgentKind::Claude));

        let paths = ["target/", ".env", "a/", "b/", "c/", "d/", "e/"].map(String::from);
        assert_eq!(super::some_of(&paths), ".env, target/, a/, b/, c/, d/ and 1 more");
    }
}
