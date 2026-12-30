//! The project's commands (run, setup, checks, worktrees) and the dialog that edits them. The
//! Changes tab runs the checks before a commit.
use super::Workspace;
use crate::{
    delivery::{Commands, Job},
    helper,
};
use gpui_kit::{
    base::{h_flex, v_flex},
    component::{
        ActiveTheme as _, Sizable as _, WindowExt as _,
        button::{Button, ButtonVariants as _},
        input::{Input, InputState, Textarea, TextareaState},
    },
    prelude::FluentBuilder as _,
    *,
};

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

    pub(super) fn save_project_commands(&mut self, id: &str, commands: Commands, cx: &mut Context<Self>) {
        if let Some(main) = self.main_checkout_id(id).filter(|main| main != id) {
            let mut shared = self.commands(&main);
            shared.worktree_create = commands.worktree_create.clone();
            shared.worktree_remove = commands.worktree_remove.clone();
            self.state.commands.insert(main, shared);
        }
        if let Some(view) = self.change_views.get(id) {
            view.update(cx, |v, cx| v.set_commands(commands.clone(), cx));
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
            self.edit_commands(&id, window, cx);
        }
    }

    /// Who drafts commit messages or pull requests, and what the active thread says it's doing.
    pub(super) fn drafting_helper(
        &self,
        job: helper::Job,
        cx: &App,
    ) -> Option<(helper::Target, crate::overview::Overview)> {
        let (agent, dir) = self.review_account(cx);
        let target = (!self.no_summaries).then(|| helper::target_if_allowed(job, agent, dir, cx)).flatten()?;
        Some((target, self.active_thread().map(|t| t.read(cx).overview.clone()).unwrap_or_default()))
    }

    /// Open the dialog that edits a project's commands.
    pub(super) fn edit_commands(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(project) = self.state.project(id) else { return };
        let title = SharedString::from(format!("Project commands · {}", project.name));
        let commands = self.commands(id);
        let suggested = crate::worktree::suggested(&self.main_checkout_path(id));
        let owner = cx.entity().downgrade();
        let view = cx.new(|cx| {
            let first = cx.new(|cx| InputState::new(window, cx).default_value(commands.run.clone()));
            let second = cx.new(|cx| InputState::new(window, cx).default_value(commands.setup.clone()));
            let body = cx.new(|cx| TextareaState::new(window, cx).auto_grow(3, 7));
            body.update(cx, |b, cx| b.set_value(commands.checks.clone(), window, cx));
            let shown = |saved: &Option<String>, found: &str| saved.clone().unwrap_or_else(|| found.to_string());
            let create = shown(&commands.worktree_create, &suggested.0);
            let remove = shown(&commands.worktree_remove, &suggested.1);
            let worktree = [create, remove].map(|command| {
                cx.new(|cx| InputState::new(window, cx).placeholder("Blank uses plain Git").default_value(command))
            });
            CommandsView {
                owner,
                id: id.into(),
                commands,
                run: first,
                setup: second,
                checks: body,
                worktree,
                suggested,
                error: None,
                focus: cx.focus_handle(),
            }
        });
        let shown = view.clone();
        window.open_dialog(cx, move |dialog, window, _| {
            dialog
                .w((window.viewport_size().width * 0.9).min(px(680.)))
                .title(title.clone())
                .overlay_closable(false)
                .on_ok(|_, _, _| false)
                .child(shown.clone())
        });
        view.update(cx, |v, cx| v.run.update(cx, |i, cx| i.focus(window, cx)));
    }
}

struct CommandsView {
    owner: WeakEntity<Workspace>,
    id: String,
    commands: Commands,
    run: Entity<InputState>,
    setup: Entity<InputState>,
    checks: Entity<TextareaState>,
    /// The commands that make and remove a worktree, and what was suggested for them.
    worktree: [Entity<InputState>; 2],
    suggested: (String, String),
    error: Option<String>,
    focus: FocusHandle,
}

impl CommandsView {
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

    fn save(&mut self, job: Option<Job>, window: &mut Window, cx: &mut Context<Self>) {
        let commands = Commands {
            run: self.run.read(cx).value().trim().into(),
            setup: self.setup.read(cx).value().trim().into(),
            checks: self.checks.read(cx).value().trim().into(),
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
            w.save_project_commands(&self.id, commands, cx);
            window.close_dialog(cx);
            if let Some(job) = job {
                if w.active_project_id().as_ref() != Some(&self.id) {
                    w.focus_project_agent(&self.id, window, cx);
                }
                w.project_job(job, window, cx);
            }
        });
    }

    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let k = &event.keystroke;
        if !k.modifiers.alt || k.modifiers.control || k.modifiers.platform {
            return;
        }
        if event.is_held {
            cx.stop_propagation();
            return;
        }
        match k.key.as_str() {
            "1" => self.run.update(cx, |i, cx| i.focus(window, cx)),
            "2" => self.setup.update(cx, |i, cx| i.focus(window, cx)),
            "3" => self.checks.update(cx, |i, cx| i.focus(window, cx)),
            "4" => self.worktree[0].update(cx, |i, cx| i.focus(window, cx)),
            "5" => self.worktree[1].update(cx, |i, cx| i.focus(window, cx)),
            "enter" => self.save(None, window, cx),
            "r" => self.save(Some(Job::Run), window, cx),
            "b" => self.save(Some(Job::Checks), window, cx),
            "s" => self.save(Some(Job::Setup), window, cx),
            _ => return,
        }
        cx.stop_propagation();
    }
}

impl Render for CommandsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, danger) = (theme.muted_foreground, theme.danger);
        let label = |s: &str| div().text_xs().text_color(muted).child(s.to_owned());
        v_flex()
            .id("project-form")
            .track_focus(&self.focus)
            .max_h(window.viewport_size().height * 0.68)
            .overflow_y_scroll()
            .gap_2()
            .text_sm()
            .capture_key_down(cx.listener(Self::key))
            .child(label("Saved on this machine. Commands run in Bash from the project folder."))
            .child(label("Run · Alt+1"))
            .child(Input::new(&self.run))
            .child(label("Setup · Alt+2 · Also runs in a worktree TJ makes with plain Git"))
            .child(Input::new(&self.setup))
            .child(label("Checks · Alt+3 · One command per line, stopping at the first failure"))
            .child(Textarea::new(&self.checks))
            .child(label("Create worktree · Alt+4 · {branch}, {name} (- for /), {base} and {path} are filled in"))
            .child(Input::new(&self.worktree[0]))
            .child(label("Remove worktree · Alt+5 · Runs in the main checkout, without a terminal"))
            .child(Input::new(&self.worktree[1]))
            .child(h_flex().gap_2().children(
                [(Job::Run, "Run · Alt+R"), (Job::Setup, "Setup · Alt+S"), (Job::Checks, "Checks · Alt+B")].map(
                    |(job, name)| {
                        Button::new(job.name())
                            .small()
                            .outline()
                            .label(name)
                            .tooltip("Save and run in a project terminal")
                            .on_click(cx.listener(move |v, _, w, cx| v.save(Some(job), w, cx)))
                    },
                ),
            ))
            .when_some(self.error.clone(), |el, err| el.child(div().text_color(danger).child(err)))
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(label("Esc closes")))
                    .child(
                        Button::new("close-project-form")
                            .small()
                            .ghost()
                            .label("Close")
                            .on_click(|_, w, cx| w.close_dialog(cx)),
                    )
                    .child(
                        Button::new("project-primary")
                            .small()
                            .primary()
                            .label("Save · Alt+Enter")
                            .on_click(cx.listener(|v, _, w, cx| v.save(None, w, cx))),
                    ),
            )
    }
}
