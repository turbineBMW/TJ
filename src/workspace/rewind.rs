//! `/rewind`: pick one of the user's messages, then take the thread back to before it (with or
//! without its files), start a new thread from there, or see what changed while it was answered.
//! [`crate::rewind`] does the work on the transcript and the files.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::{
    assets::IconName,
    base::{h_flex, v_flex},
    component::{
        ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _,
        button::{Button, ButtonVariants as _},
        checkbox::Checkbox,
    },
    prelude::FluentBuilder as _,
    *,
};

use super::Workspace;
use crate::agent::AgentKind;
use crate::changes::{ProjectChanges, ReviewView};
use crate::rewind::{self, Before, Cut, File, Plan};
use crate::store::{Record, TranscriptWriter, read_transcript};

const ROW_HEIGHT: f32 = 30.;
const MAX_LIST_HEIGHT: f32 = 240.;
const MAX_FILES_HEIGHT: f32 = 200.;

/// What the workspace needs to know to continue a thread from a [`Cut`].
struct Resumed {
    session: Option<String>,
    at: Option<String>,
    told: bool,
}

/// The agent's own session goes back if it's still the same agent and account, and it can.
fn resumed(before: &Before, agent: AgentKind, account: &str) -> Resumed {
    match before {
        Before::Nothing => Resumed { session: None, at: None, told: false },
        Before::At(p)
            if p.agent == agent && agent == AgentKind::Claude && p.account == account && p.message.is_some() =>
        {
            Resumed { session: Some(p.session.clone()), at: p.message.clone(), told: false }
        }
        _ => Resumed { session: None, at: None, told: true },
    }
}

fn plural(n: usize, one: &str) -> String {
    format!("{n} {one}{}", if n == 1 { "" } else { "s" })
}

impl Workspace {
    /// The project folder and thread account behind `thread_id`.
    fn rewind_context(&self, thread_id: &str) -> Option<(PathBuf, AgentKind, String)> {
        let (project, meta) = self.state.thread(thread_id)?;
        let account = self.accounts.resolve(meta.account.as_deref(), project.account.as_deref()).id.clone();
        Some((project.path.clone(), meta.agent, account))
    }

    pub(super) fn open_rewind(
        &mut self,
        thread_id: &str,
        prompt: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((dir, ..)) = self.rewind_context(thread_id) else { return };
        // What the project's other threads edited isn't this one's to put back.
        let project = self.state.thread(thread_id).map(|(p, _)| p.id.clone());
        let others: HashSet<String> = self
            .threads
            .iter()
            .filter(|(id, _)| *id != thread_id && self.state.thread(id).map(|(p, _)| &p.id) == project.as_ref())
            .flat_map(|(_, thread)| thread.read(cx).touched.iter().cloned())
            .collect();
        let transcript = self.paths.transcript(thread_id);
        let (workspace, id) = (cx.entity().downgrade(), thread_id.to_owned());
        let view = cx.new(|cx| RewindView::new(workspace, id, dir, transcript, others, prompt, cx));
        let (shown, confirm) = (view.clone(), view.clone());
        window.open_dialog(cx, move |dialog, window, cx| {
            let confirm = confirm.clone();
            let working = shown.read(cx).working;
            dialog
                .overlay_closable(!working)
                .keyboard(!working)
                .close_button(!working)
                .w((window.viewport_size().width * 0.9).min(px(680.)))
                .title("Go back to a message")
                .on_ok(move |_, window, cx| {
                    confirm.update(cx, |v, cx| v.go_back(true, window, cx));
                    false
                })
                .child(shown.clone())
        });
        let focus = view.read(cx).focus.clone();
        window.focus(&focus, cx);
    }

    /// Take the thread back to before message `prompt`. Its files are already back.
    fn rewind_thread(
        &mut self,
        thread_id: &str,
        prompt: usize,
        note: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let (_, agent, account) = self.rewind_context(thread_id).ok_or_else(|| anyhow::anyhow!("no such thread"))?;
        let thread = self.ensure_thread(thread_id, window, cx).ok_or_else(|| anyhow::anyhow!("no such thread"))?;
        anyhow::ensure!(!thread.read(cx).is_busy(), "The agent started working again. Stop it first.");
        let cut = rewind::cut(read_transcript(&self.paths.transcript(thread_id)), prompt)
            .ok_or_else(|| anyhow::anyhow!("That message is gone from the conversation."))?;
        let to = resumed(&cut.before, agent, &account);
        let draft = thread.update(cx, |t, cx| {
            t.append(Record::Rewound {
                prompt,
                told: to.told,
                cost_usd: t.cost(),
                note: format!("Went back to before a message.{note}{}", told_note(to.told)),
            });
            let mut draft = t.take_draft(window, cx);
            draft.put_first(&cut.text, t.load_attachments(&cut.images));
            draft
        });
        if let Some(meta) = self.state.thread_mut(thread_id) {
            meta.session_account = to.session.as_ref().map(|_| account);
            meta.session_id = to.session;
            meta.resume_at = to.at;
            meta.handoff_from = to.told.then_some(agent);
        }
        // The view is made again from the transcript; dropping it ends the agent's process.
        self.mobile_events.remove(thread_id);
        self.threads.remove(thread_id);
        self.open_with_draft(thread_id, draft, window, cx);
        Ok(())
    }

    /// Start a new thread with the conversation as it was before message `prompt`.
    fn fork_thread(
        &mut self,
        thread_id: &str,
        prompt: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let (_, agent, account) = self.rewind_context(thread_id).ok_or_else(|| anyhow::anyhow!("no such thread"))?;
        let source = self.state.thread(thread_id).map(|(p, m)| (p.id.clone(), m.clone()));
        let (project, source) = source.ok_or_else(|| anyhow::anyhow!("no such thread"))?;
        let Cut { kept, before, text, images, .. } =
            rewind::cut(read_transcript(&self.paths.transcript(thread_id)), prompt)
                .ok_or_else(|| anyhow::anyhow!("That message is gone from the conversation."))?;
        let to = resumed(&before, agent, &account);

        let id = self.state.new_thread(&project).ok_or_else(|| anyhow::anyhow!("no such project"))?;
        let copied = (|| -> anyhow::Result<()> {
            let (from, path) = (self.paths.transcript(thread_id), self.paths.transcript(&id));
            let mut writer = TranscriptWriter::open(&path)?;
            for record in &kept {
                writer.append(record)?;
            }
            let title = source.title.as_deref().unwrap_or("another thread");
            writer.append(&Record::Rewound {
                prompt,
                told: to.told,
                cost_usd: 0.0,
                note: format!("Forked from “{title}”. Both threads work on the same files.{}", told_note(to.told)),
            })?;
            let (from, dir) = (crate::composer::files_dir(&from), crate::composer::files_dir(&path));
            if let Ok(files) = std::fs::read_dir(&from) {
                std::fs::create_dir_all(&dir)?;
                for file in files.flatten() {
                    let target = dir.join(file.file_name());
                    // They never change, so a second name for the same file does.
                    if std::fs::hard_link(file.path(), &target).is_err() {
                        std::fs::copy(file.path(), &target)?;
                    }
                }
            }
            Ok(())
        })();
        if let Err(err) = copied {
            self.state.remove_thread(&id);
            self.paths.delete_thread_files(&id);
            return Err(err);
        }
        if let Some(meta) = self.state.thread_mut(&id) {
            let new = meta.clone();
            *meta = crate::store::ThreadMeta {
                id: new.id,
                created_at: new.created_at,
                updated_at: new.updated_at,
                title: source.title.map(|t| format!("{t} (fork)")),
                session_account: to.session.as_ref().map(|_| account),
                session_id: to.session,
                resume_at: to.at,
                handoff_from: to.told.then_some(agent),
                archived: false,
                unseen: None,
                ..source
            };
        }
        let mut draft = crate::thread::Draft::default();
        if let Some(thread) = self.ensure_thread(&id, window, cx) {
            draft.put_first(&text, thread.read(cx).load_attachments(&images));
        }
        self.open_with_draft(&id, draft, window, cx);
        Ok(())
    }

    fn open_with_draft(
        &mut self,
        thread_id: &str,
        draft: crate::thread::Draft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_thread(thread_id, window, cx);
        if let Some(thread) = self.threads.get(thread_id).cloned() {
            thread.update(cx, |t, cx| t.put_draft(draft, window, cx));
            let focus = thread.read(cx).prompt_focus(cx);
            window.focus(&focus, cx);
        }
        self.save();
        cx.notify();
    }

    /// Show what changed in the project while the agent answered message `prompt`.
    pub(super) fn show_turn_changes(
        &mut self,
        thread_id: &str,
        prompt: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((dir, ..)) = self.rewind_context(thread_id) else { return };
        let transcript = self.paths.transcript(thread_id);
        let (root, id) = (dir.clone(), thread_id.to_owned());
        let patch = cx.background_executor().spawn(async move {
            let turns = rewind::turns_of(&read_transcript(&transcript), prompt);
            rewind::turn_patch(&dir, &turns)
        });
        cx.spawn_in(window, async move |this, cx| {
            let patch = patch.await;
            let _ = this.update_in(cx, |w: &mut Workspace, window, cx| {
                let patch = match patch {
                    Ok(patch) if !patch.trim().is_empty() => patch,
                    nothing => {
                        let why = nothing.map_or_else(|e| format!("{e:#}"), |_| "That turn changed no files.".into());
                        if let Some(thread) = w.threads.get(&id) {
                            thread.update(cx, |t, cx| t.tell(why, cx));
                        }
                        return;
                    }
                };
                let changes = cx.new(|cx| ProjectChanges::from_fixed_patch(root, &patch, cx));
                let view = cx.new(|cx| ReviewView::with_navigator(changes, true, cx));
                Workspace::open_diff_dialog(view, "Changed in this turn".into(), window, cx);
            });
        })
        .detach();
    }

    /// Forget the file snapshots of threads that are deleted.
    pub(super) fn forget_snapshots(&self, dir: PathBuf, threads: Vec<String>, cx: &App) {
        cx.background_executor()
            .spawn(async move {
                for thread in threads {
                    // Outside Git, or with the folder gone, there are none.
                    let _ = rewind::forget(&dir, &thread);
                }
            })
            .detach();
    }
}

fn told_note(told: bool) -> &'static str {
    if told { " Your next message starts a new agent session, with this conversation as context." } else { "" }
}

enum Files {
    Loading,
    Ready(Plan),
    /// Why files can't be put back.
    Unknown(String),
}

pub(super) struct RewindView {
    workspace: WeakEntity<Workspace>,
    thread_id: String,
    dir: PathBuf,
    others: Arc<HashSet<String>>,
    records: Arc<Vec<Record>>,
    /// The first line of each of the user's messages, oldest first.
    messages: Vec<SharedString>,
    selected: usize,
    files: Files,
    /// The files to put back, by their place in the plan.
    picked: HashSet<usize>,
    /// Bumped when another message is picked, so an older plan that arrives late is dropped.
    run: u64,
    /// Files are being put back.
    working: bool,
    error: Option<String>,
    focus: FocusHandle,
    scroll: UniformListScrollHandle,
}

impl RewindView {
    fn new(
        workspace: WeakEntity<Workspace>,
        thread_id: String,
        dir: PathBuf,
        transcript: PathBuf,
        others: HashSet<String>,
        prompt: Option<usize>,
        cx: &mut Context<Self>,
    ) -> Self {
        let read = cx.background_executor().spawn(async move { read_transcript(&transcript) });
        cx.spawn(async move |this, cx| {
            let records = read.await;
            let _ = this.update(cx, |v: &mut Self, cx| {
                v.messages = records
                    .iter()
                    .filter_map(|r| match r {
                        Record::Prompt { text, .. } => {
                            Some(text.lines().find(|l| !l.trim().is_empty()).unwrap_or("Image").to_owned().into())
                        }
                        _ => None,
                    })
                    .collect();
                v.records = Arc::new(records);
                if v.messages.is_empty() {
                    v.files = Files::Unknown("There are no messages to go back to yet.".into());
                    cx.notify();
                    return;
                }
                let last = v.messages.len().saturating_sub(1);
                v.select(prompt.unwrap_or(last).min(last), cx);
            });
        })
        .detach();
        // Closed without going back: the snapshot taken for the plan isn't needed.
        cx.on_release(|v, cx| v.drop_plan(cx)).detach();
        Self {
            workspace,
            thread_id,
            dir,
            others: Arc::new(others),
            records: Arc::default(),
            messages: Vec::new(),
            selected: 0,
            files: Files::Loading,
            picked: HashSet::new(),
            run: 0,
            working: false,
            error: None,
            focus: cx.focus_handle(),
            scroll: UniformListScrollHandle::new(),
        }
    }

    fn drop_plan(&mut self, cx: &App) {
        if let Files::Ready(plan) = std::mem::replace(&mut self.files, Files::Loading) {
            cx.background_executor().spawn(async move { plan.drop_undo() }).detach();
        }
    }

    fn select(&mut self, prompt: usize, cx: &mut Context<Self>) {
        if self.messages.is_empty() || self.working {
            return;
        }
        self.drop_plan(cx);
        self.selected = prompt;
        self.scroll.scroll_to_item(prompt, ScrollStrategy::Nearest);
        self.picked.clear();
        self.error = None;
        self.run += 1;
        let run = self.run;
        let (records, dir, others) = (self.records.clone(), self.dir.clone(), self.others.clone());
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            // Moving through the list doesn't look at the files of every message passed.
            executor.timer(std::time::Duration::from_millis(120)).await;
            if !this.read_with(cx, |v, _| v.run == run).unwrap_or(false) {
                return;
            }
            let plan = executor
                .spawn(async move {
                    let cut = rewind::cut(records.to_vec(), prompt);
                    rewind::plan(&dir, &cut.map(|c| c.turns).unwrap_or_default(), &others)
                })
                .await;
            let late = this.update(cx, |v: &mut Self, cx| {
                if v.run != run {
                    return plan.ok();
                }
                v.files = match plan {
                    Ok(plan) => {
                        v.picked = (0..plan.files.len()).filter(|ix| !plan.files[*ix].shared).collect();
                        Files::Ready(plan)
                    }
                    Err(err) => Files::Unknown(format!("{err:#}")),
                };
                cx.notify();
                None
            });
            if let Ok(Some(plan)) = late {
                executor.spawn(async move { plan.drop_undo() }).await;
            }
        })
        .detach();
        cx.notify();
    }

    fn busy(&self, cx: &App) -> bool {
        self.workspace
            .upgrade()
            .and_then(|w| w.read(cx).threads.get(&self.thread_id).map(|t| t.read(cx).is_busy()))
            .unwrap_or(false)
    }

    /// Take the thread back, and the picked files with it if `files`.
    pub(super) fn go_back(&mut self, files: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.working || self.messages.is_empty() || self.busy(cx) {
            return;
        }
        let wanted: Vec<File> = match (&self.files, files) {
            // Enter before the files are known would leave them behind unsaid.
            (Files::Loading, true) => return,
            (Files::Ready(plan), true) => {
                let mut picked: Vec<_> = self.picked.iter().copied().collect();
                picked.sort_unstable();
                picked.iter().filter_map(|ix| plan.files.get(*ix).cloned()).collect()
            }
            _ => Vec::new(),
        };
        self.error = None;
        let prompt = self.selected;
        let plan = match &self.files {
            Files::Ready(plan) if !wanted.is_empty() => plan.clone(),
            _ => return self.finish(prompt, "", window, cx),
        };
        self.working = true;
        cx.notify();
        let note = format!(" {} put back. To undo that: {}", plural(wanted.len(), "file"), plan.undo_command());
        // From here on the snapshot of now is kept: it's what undoes this.
        self.files = Files::Loading;
        self.hold(true, cx);
        let restored = cx.background_executor().spawn(async move { (plan.restore(&wanted), plan) });
        // Holds on to this view, so the conversation goes back with the files whatever happens.
        let view = cx.entity();
        cx.spawn_in(window, async move |_, cx| {
            let (restored, plan) = restored.await;
            let _ = view.update_in(cx, |v: &mut Self, window, cx| {
                v.working = false;
                v.hold(false, cx);
                match restored {
                    Ok(()) => v.finish(prompt, &note, window, cx),
                    Err(failed) if failed.touched => {
                        let text = format!(
                            "Not every file could be put back: {:#}. The conversation stays as it is. To undo what was: {}",
                            failed.error,
                            plan.undo_command()
                        );
                        v.files = Files::Unknown("Some were changed.".into());
                        v.tell(text.clone(), cx);
                        v.error = Some(text);
                    }
                    Err(failed) => {
                        v.files = Files::Ready(plan);
                        v.error = Some(format!("{:#}", failed.error));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Keep messages from reaching the agent while its files are going back.
    fn hold(&self, hold: bool, cx: &mut Context<Self>) {
        if let Some(thread) = self.workspace.upgrade().and_then(|w| w.read(cx).threads.get(&self.thread_id).cloned()) {
            thread.update(cx, |t, _| t.held = hold);
        }
    }

    fn tell(&self, text: String, cx: &mut Context<Self>) {
        if let Some(thread) = self.workspace.upgrade().and_then(|w| w.read(cx).threads.get(&self.thread_id).cloned()) {
            thread.update(cx, |t, cx| t.tell(text, cx));
        }
    }

    fn finish(&mut self, prompt: usize, note: &str, window: &mut Window, cx: &mut Context<Self>) {
        let (id, note) = (self.thread_id.clone(), note.to_owned());
        self.then_close(window, cx, move |w, window, cx| {
            // The files are back either way, so how to undo that is said either way.
            w.rewind_thread(&id, prompt, &note, window, cx).map_err(|err| anyhow::anyhow!("{err:#}{note}"))
        });
    }

    fn fork(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.working || self.messages.is_empty() {
            return;
        }
        let (id, prompt) = (self.thread_id.clone(), self.selected);
        self.then_close(window, cx, move |w, window, cx| w.fork_thread(&id, prompt, window, cx));
    }

    fn then_close(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        act: impl FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>) -> anyhow::Result<()> + 'static,
    ) {
        let (workspace, view) = (self.workspace.clone(), cx.entity());
        // The workspace asks this view's thread things, so it's let go of first. The dialog
        // closes first too: closing gives the focus back to where it was.
        window.defer(cx, move |window, cx| {
            window.close_dialog(cx);
            let done = workspace.update(cx, |w, cx| act(w, window, cx));
            if let Ok(Err(err)) = done {
                let id = view.read(cx).thread_id.clone();
                let _ = workspace.update(cx, |w, cx| {
                    if let Some(thread) = w.threads.get(&id) {
                        thread.update(cx, |t, cx| t.tell(format!("Could not go back: {err:#}"), cx));
                    }
                });
            }
        });
    }

    fn show_changes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.messages.is_empty() || self.working {
            return;
        }
        let (id, prompt, workspace) = (self.thread_id.clone(), self.selected, self.workspace.clone());
        window.defer(cx, move |window, cx| {
            window.close_dialog(cx);
            let _ = workspace.update(cx, |w, cx| w.show_turn_changes(&id, prompt, window, cx));
        });
    }

    fn toggle(&mut self, ix: usize, cx: &mut Context<Self>) {
        if let Files::Ready(plan) = &self.files
            && ix < plan.files.len()
            && !self.working
        {
            if !self.picked.remove(&ix) {
                self.picked.insert(ix);
            }
            cx.notify();
        }
    }

    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let (key, keys) = (event.keystroke.key.as_str(), event.keystroke.modifiers);
        let last = self.messages.len().saturating_sub(1);
        match (key, keys.alt) {
            ("up", false) => self.select(self.selected.saturating_sub(1), cx),
            ("down", false) => self.select((self.selected + 1).min(last), cx),
            ("home", false) => self.select(0, cx),
            ("end", false) => self.select(last, cx),
            ("c", true) => self.go_back(false, window, cx),
            ("f", true) => self.fork(window, cx),
            ("d", true) => self.show_changes(window, cx),
            (digit @ ("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9"), true) => {
                self.toggle(digit.parse::<usize>().unwrap_or(1) - 1, cx)
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    fn render_files(&self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let line = |text: String| div().text_sm().text_color(muted).child(text).into_any_element();
        let plan = match &self.files {
            Files::Loading if self.working => return line("Putting the files back…".into()),
            Files::Loading => return line("Looking at the files…".into()),
            Files::Unknown(why) if self.messages.is_empty() => return line(why.clone()),
            Files::Unknown(why) => return line(format!("Files stay as they are. {why}")),
            Files::Ready(plan) if plan.files.is_empty() => {
                return line("The agent changed no files since this message.".into());
            }
            Files::Ready(plan) => plan,
        };
        let any_shared = plan.files.iter().any(|f| f.shared);
        v_flex()
            .gap_1()
            .child(div().text_sm().child(format!("{} changed since. Picked files go back.", {
                plural(plan.files.len(), "file")
            })))
            .child(
                v_flex().id("rewind-files").max_h(px(MAX_FILES_HEIGHT)).overflow_y_scroll().gap_1().children(
                    plan.files.iter().enumerate().map(|(ix, file)| {
                        let about = match (file.delete, file.shared) {
                            (true, true) => "new since, delete · maybe changed elsewhere too",
                            (true, false) => "new since, delete",
                            (false, true) => "maybe changed elsewhere too",
                            (false, false) => "",
                        };
                        h_flex()
                            .gap_2()
                            .child(
                                Checkbox::new(("rewind-file", ix))
                                    .checked(self.picked.contains(&ix))
                                    .label(file.name())
                                    .on_click(cx.listener(move |v, _, _, cx| v.toggle(ix, cx))),
                            )
                            .child(div().text_xs().text_color(muted).child(about))
                    }),
                ),
            )
            .when(any_shared, |el| {
                el.child(div().text_xs().text_color(muted).child(
                    "Files you or another thread changed too, or may have, aren't picked: going back would undo those changes as well.",
                ))
            })
            .into_any_element()
    }
}

impl Render for RewindView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.busy(cx);
        let theme = cx.theme();
        let (muted, picked, hover, danger) =
            (theme.muted_foreground, theme.accent, theme.accent.opacity(0.5), theme.danger);
        let (messages, selected, view) = (self.messages.clone(), self.selected, cx.entity().downgrade());
        let count = messages.len();
        let list = uniform_list("rewind-messages", count, move |range, _, _| {
            range
                .map(|ix| {
                    let view = view.clone();
                    h_flex()
                        .id(("rewind-message", ix))
                        .h(px(ROW_HEIGHT))
                        .px_2()
                        .gap_2()
                        .rounded_md()
                        .cursor_pointer()
                        .when(ix == selected, |el| el.bg(picked))
                        .hover(|el| el.bg(hover))
                        .on_click(move |_, _, cx| {
                            let _ = view.update(cx, |v, cx| v.select(ix, cx));
                        })
                        .child(div().flex_none().text_xs().text_color(muted).child(format!("{}", ix + 1)))
                        .child(div().flex_1().min_w_0().truncate().text_sm().child(messages[ix].clone()))
                })
                .collect()
        })
        .track_scroll(&self.scroll)
        .h(px((count as f32 * ROW_HEIGHT).clamp(ROW_HEIGHT, MAX_LIST_HEIGHT)));

        let files = self.render_files(cx);
        let loading = matches!(self.files, Files::Loading);
        let with_files = !self.picked.is_empty();
        let off = busy || self.working || count == 0;
        v_flex()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .gap_3()
            .child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child("The conversation goes back to before the message, which returns to the prompt box."),
            )
            .child(list)
            .child(files)
            .when(busy, |el| {
                el.child(div().text_sm().text_color(muted).child(
                    "The agent is working. Stop it to go back; a fork works now.",
                ))
            })
            .when_some(self.error.clone(), |el, error| el.child(div().text_sm().text_color(danger).child(error)))
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        Button::new("rewind-go")
                            .primary()
                            .small()
                            .icon(IconName::Undo2)
                            .label(if with_files { "Go back with files" } else { "Go back" })
                            .loading(self.working)
                            .disabled(off || loading)
                            .on_click(cx.listener(|v, _, window, cx| v.go_back(true, window, cx))),
                    )
                    .when(with_files, |el| {
                        el.child(
                            Button::new("rewind-chat")
                                .small()
                                .label("Conversation only")
                                .disabled(off)
                                .on_click(cx.listener(|v, _, window, cx| v.go_back(false, window, cx))),
                        )
                    })
                    .child(
                        Button::new("rewind-fork")
                            .small()
                            .icon(IconName::GitFork)
                            .label("Fork")
                            .disabled(self.working || count == 0)
                            .on_click(cx.listener(|v, _, window, cx| v.fork(window, cx))),
                    )
                    .child(
                        Button::new("rewind-changes")
                            .ghost()
                            .small()
                            .label("What it changed")
                            .disabled(self.working || count == 0)
                            .on_click(cx.listener(|v, _, window, cx| v.show_changes(window, cx))),
                    ),
            )
            .child(div().text_xs().text_color(muted).child(
                "↑↓ message · Enter go back · Alt+C conversation only · Alt+F fork · Alt+D what it changed · Alt+1–9 pick files",
            ))
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::open_quiet;
    use super::Workspace;
    use crate::agent::{AgentEvent, AgentKind, ScriptedAgent};
    use crate::store::State;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{Entity, TestAppContext, VisualTestContext};
    use std::path::Path;

    fn git(dir: &Path, args: &[&str]) {
        assert!(std::process::Command::new("git").arg("-C").arg(dir).args(args).status().unwrap().success());
    }

    /// Send `text`, change a file as the agent would, and end the turn at `message`.
    fn turn(
        workspace: &Entity<Workspace>,
        id: &str,
        text: &str,
        message: &str,
        dir: &Path,
        cx: &mut VisualTestContext,
    ) {
        let thread = workspace.read_with(cx, |w, _| w.threads[id].clone());
        thread.update(cx, |t, cx| {
            t.send(text, cx);
            t.handle(AgentEvent::SessionInfo { session_id: "session".into(), model: None }, cx);
        });
        cx.run_until_parked();
        std::fs::write(dir.join("a.txt"), format!("{text}\n")).unwrap();
        thread.update(cx, |t, cx| {
            t.handle(AgentEvent::TextStarted, cx);
            t.handle(AgentEvent::TextDelta(format!("Reply to {text}")), cx);
            t.handle(AgentEvent::MessageId(message.into()), cx);
            t.handle(
                AgentEvent::TurnFinished {
                    cost_usd: Some(0.5),
                    process_total_usd: None,
                    duration_ms: None,
                    is_error: false,
                    error: None,
                },
                cx,
            );
        });
        cx.run_until_parked();
    }

    fn settle(cx: &mut VisualTestContext) {
        cx.executor().advance_clock(std::time::Duration::from_millis(200));
        cx.run_until_parked();
        cx.update(|window, cx| window.render_frame(cx));
        cx.run_until_parked();
    }

    #[gpui_kit::test]
    fn a_thread_goes_back_and_forks_from_the_keyboard(cx: &mut TestAppContext) {
        let (window, workspace, paths, dir) = open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        git(&dir, &["init", "-q"]);
        std::fs::write(dir.join("a.txt"), "original\n").unwrap();
        let id = workspace.read_with(cx, |w, _| w.active.clone().unwrap());
        let thread = workspace.read_with(cx, |w, _| w.threads[&id].clone());
        let (agent, _events) = ScriptedAgent::start(vec![]);
        thread.update(cx, |t, _| t.attach_scripted(agent));
        turn(&workspace, &id, "one", "m1", &dir, cx);
        turn(&workspace, &id, "two", "m2", &dir, cx);
        turn(&workspace, &id, "three", "m3", &dir, cx);

        // Up from the latest message picks the second; Alt+F forks there and leaves the files.
        thread.update_in(cx, |t, window, cx| t.set_prompt("half typed", window, cx));
        let focus = |cx: &mut VisualTestContext| {
            workspace.update_in(cx, |w, window, cx| {
                let id = w.active.clone().unwrap();
                let focus = w.threads[&id].read(cx).prompt_focus(cx);
                window.focus(&focus, cx);
            });
            settle(cx);
        };
        focus(cx);
        cx.simulate_keystrokes("ctrl-alt-m");
        settle(cx);
        cx.simulate_keystrokes("up");
        settle(cx);
        cx.simulate_keystrokes("alt-f");
        settle(cx);
        let fork = workspace.read_with(cx, |w, _| w.active.clone().unwrap());
        assert_ne!(fork, id);
        workspace.read_with(cx, |w, cx| {
            let t = w.threads[&fork].read(cx);
            assert_eq!(t.prompt_text(cx), "two");
            assert_eq!((t.session_id.as_deref(), t.resume_at.as_deref()), (Some("session"), Some("m1")));
            assert_eq!(t.cost(), 0.0, "what the other thread spent isn't counted twice");
            assert!(t.recent_requests(5).iter().all(|r| r != "two"));
        });
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "three\n");

        // Enter takes the first thread back, with the file.
        workspace.update_in(cx, |w, window, cx| w.open_thread(&id, window, cx));
        focus(cx);
        cx.simulate_keystrokes("ctrl-alt-m");
        settle(cx);
        cx.simulate_keystrokes("up");
        settle(cx);
        cx.simulate_keystrokes("enter");
        settle(cx);
        assert!(!cx.update(gpui_kit::component::WindowExt::has_active_dialog));
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one\n");
        workspace.read_with(cx, |w, cx| {
            assert_eq!(w.active.as_deref(), Some(id.as_str()));
            let t = w.threads[&id].read(cx);
            assert_eq!(t.prompt_text(cx), "two\n\nhalf typed", "what was typed is kept");
            assert_eq!(t.resume_at.as_deref(), Some("m1"));
            assert_eq!(t.cost(), 1.5, "it was still spent");
            assert_eq!(t.recent_requests(5), ["one"]);
            assert!(!t.has_pending_handoff());
        });
        let saved = State::load(&paths).unwrap();
        let meta = saved.thread(&id).unwrap().1;
        assert_eq!((meta.session_id.as_deref(), meta.resume_at.as_deref()), (Some("session"), Some("m1")));

        // Once the new session has begun there's nothing to go back to anymore.
        workspace.read_with(cx, |w, _| w.threads[&id].clone()).update(cx, |t, cx| {
            t.handle(AgentEvent::SessionInfo { session_id: "next".into(), model: None }, cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |w, _| assert_eq!(w.state.thread(&id).unwrap().1.resume_at, None));
    }

    #[gpui_kit::test]
    fn nothing_gets_between_the_files_and_the_conversation(cx: &mut TestAppContext) {
        let (window, workspace, _, dir) = open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        git(&dir, &["init", "-q"]);
        std::fs::write(dir.join("a.txt"), "original\n").unwrap();
        let id = workspace.read_with(cx, |w, _| w.active.clone().unwrap());
        let thread = workspace.read_with(cx, |w, _| w.threads[&id].clone());
        let (agent, _events) = ScriptedAgent::start(vec![]);
        thread.update(cx, |t, _| t.attach_scripted(agent));
        turn(&workspace, &id, "one", "m1", &dir, cx);
        workspace.update_in(cx, |w, window, cx| w.open_rewind(&id, None, window, cx));
        settle(cx);
        // The dialog is on this thread's only message.
        cx.dispatch_keystroke(window, gpui_kit::Keystroke::parse("enter").unwrap());
        // The files are on their way: neither Escape nor a message changes that.
        cx.dispatch_keystroke(window, gpui_kit::Keystroke::parse("escape").unwrap());
        thread.update(cx, |t, cx| {
            if t.held {
                t.send("from a watch", cx);
                assert_eq!(t.recent_requests(5), ["one"]);
            }
        });
        settle(cx);
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "original\n");
        workspace.read_with(cx, |w, cx| {
            let t = w.threads[&id].read(cx);
            assert!(!t.held && t.recent_requests(5).is_empty());
            assert_eq!(t.prompt_text(cx), "one");
        });
        let refs = std::process::Command::new("git").arg("-C").arg(&dir).args(["for-each-ref"]).output().unwrap();
        assert!(String::from_utf8_lossy(&refs.stdout).contains("/before"), "what undoes it is kept");
    }

    #[gpui_kit::test]
    fn an_agent_that_cannot_go_back_is_told_the_conversation(cx: &mut TestAppContext) {
        let (window, workspace, _, dir) = open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let id = workspace.read_with(cx, |w, _| w.active.clone().unwrap());
        workspace.update_in(cx, |w, window, cx| w.switch_agent(&id, AgentKind::Codex, window, cx));
        let (agent, _events) = ScriptedAgent::start(vec![]);
        workspace.read_with(cx, |w, _| w.threads[&id].clone()).update(cx, |t, _| t.attach_scripted(agent));
        turn(&workspace, &id, "one", "m1", &dir, cx);
        turn(&workspace, &id, "two", "m2", &dir, cx);
        workspace.update_in(cx, |w, window, cx| w.rewind_thread(&id, 1, "", window, cx).unwrap());
        workspace.read_with(cx, |w, cx| {
            let t = w.threads[&id].read(cx);
            assert!(t.session_id.is_none() && t.has_pending_handoff());
        });
        // Back to the very first message there's nothing to tell.
        workspace.update_in(cx, |w, window, cx| w.rewind_thread(&id, 0, "", window, cx).unwrap());
        workspace.read_with(cx, |w, cx| {
            let t = w.threads[&id].read(cx);
            assert!(t.session_id.is_none() && !t.has_pending_handoff());
        });
    }

    #[gpui_kit::test]
    fn a_working_agent_is_not_taken_back(cx: &mut TestAppContext) {
        let (window, workspace, _, dir) = open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let id = workspace.read_with(cx, |w, _| w.active.clone().unwrap());
        let thread = workspace.read_with(cx, |w, _| w.threads[&id].clone());
        let (agent, _events) = ScriptedAgent::start(vec![]);
        thread.update(cx, |t, _| t.attach_scripted(agent));
        turn(&workspace, &id, "one", "m1", &dir, cx);
        thread.update(cx, |t, cx| t.send("two", cx));
        workspace.update_in(cx, |w, window, cx| {
            assert!(w.rewind_thread(&id, 0, "", window, cx).is_err());
            assert_eq!(w.threads[&id].read(cx).recent_requests(5).len(), 2);
        });
    }
}
