use super::*;
use anyhow::{Context as _, Result, ensure};
use serde_json::{Value, json};

impl Workspace {
    pub(crate) fn reattach(&mut self, window: &mut Window, visible: bool, cx: &mut Context<Self>) {
        self.window_active = visible && window.is_window_active();
        self.watch_attention(window, cx);
        self.watch_projects(window, cx);
        let workspace = cx.entity().downgrade();
        window.on_window_should_close(cx, move |_, cx| {
            let _ = workspace.update(cx, |w, cx| w.save_layouts(cx));
            true
        });
        // A new window has nothing focused, and keys then never reach the workspace's shortcuts.
        if let Some(panes) = self.active_project_id().and_then(|id| self.panes.get(&id).cloned()) {
            panes.update(cx, |p, cx| p.focus_active(window, cx));
        }
        cx.notify();
    }
    pub(crate) fn mobile_project(&self, b: &Value) -> Result<store::Project> {
        self.state.project(b["project"].as_str().unwrap_or_default()).cloned().context("Unknown project")
    }

    /// The event a phone shows for a thread: an open request, or else a turn that ended.
    fn mobile_event(&self, thread: &str, cx: &App) -> Option<Value> {
        let pending = self.threads.get(thread).and_then(|t| t.read(cx).mobile_pending());
        let ended = self.mobile_events.get(thread).filter(|(kind, _)| !kind.is_waiting());
        pending.or_else(|| ended.map(|(kind, key)| json!({"kind":kind,"key":key})))
    }

    /// The password prompts phones may see and answer: none when that is turned off in Settings.
    pub(crate) fn mobile_prompts(&self, cx: &App) -> &[Value] {
        let on = cx.try_global::<crate::settings::Settings>().is_none_or(|s| s.phone_prompts);
        if on { &self.askpass } else { &[] }
    }

    /// Whether a phone may send this answer: the prompt is still open, and it's the one the phone
    /// showed, word for word. Gives what to tell the user on the computer.
    pub(crate) fn mobile_answer(&self, b: &Value, cx: &App) -> Result<gpui_kit::SystemNotification> {
        let prompts = self.mobile_prompts(cx);
        let prompt = prompts.iter().find(|p| p["id"] == b["prompt"]);
        let prompt = prompt.context("That prompt is gone. It was answered on the computer, or it timed out.")?;
        ensure!(b["challenge"].is_string(), "Update TJ on the phone to answer prompts.");
        ensure!(b["challenge"] == prompt["challenge"], "That prompt has changed. Check it again before you answer.");
        Ok(crate::askpass::notice(prompt, b["ok"] == true))
    }

    /// Calls `changed` whenever something a waiting phone asked about in `b` may have changed.
    pub(crate) fn mobile_watch(
        workspace: &Entity<Self>,
        b: &Value,
        changed: impl Fn() + Clone + 'static,
        cx: &mut App,
    ) -> Vec<Subscription> {
        let w = workspace.read(cx);
        // Text that streams in only changes the thread, not the workspace.
        let thread = w.threads.get(b["thread"].as_str().unwrap_or_default()).cloned();
        let panes = w.panes.get(b["project"].as_str().unwrap_or_default()).filter(|_| b["op"] == "terminal").cloned();
        let terminal = panes.as_ref().and_then(|p| p.read(cx).any_terminal());
        let mut watched = Vec::new();
        if let Some(thread) = thread {
            let changed = changed.clone();
            watched.push(cx.observe(&thread, move |_, _| changed()));
        }
        if let Some(panes) = panes {
            let changed = changed.clone();
            watched.push(cx.observe(&panes, move |_, _| changed()));
        }
        if let Some(terminal) = terminal {
            let changed = changed.clone();
            watched.push(cx.observe(&terminal, move |_, _| changed()));
        }
        if b["op"] == "snapshot" {
            watched.push(cx.observe(workspace, move |_, _| changed()));
        }
        watched
    }

    /// Every thread with an event and every password prompt, for the relay. It sees these
    /// unsealed, so they hold no text. A prompt's thread is empty when no agent of TJ's caused it.
    pub(crate) fn mobile_alerts(&self, cx: &App) -> Vec<Value> {
        let threads = self.state.projects.iter().flat_map(|p| &p.threads);
        let prompts =
            self.mobile_prompts(cx).iter().map(|p| json!({"thread":p["thread"],"kind":"askpass","key":p["id"]}));
        threads
            .filter_map(|t| {
                let event = self.mobile_event(&t.id, cx)?;
                Some(json!({"thread":t.id,"kind":event["kind"],"key":event["key"]}))
            })
            .chain(prompts)
            .collect()
    }

    pub(crate) fn mobile(&mut self, b: &Value, window: &mut Window, cx: &mut Context<Self>) -> Result<Value> {
        let op = b["op"].as_str().context("Missing operation")?;
        let id = b["thread"].as_str().unwrap_or_default();
        let text = b["text"].as_str().unwrap_or_default().trim();
        let project = b["project"].as_str().unwrap_or_default();
        match op {
            "snapshot" => {
                let detail = if id.is_empty() || self.state.thread(id).is_none() {
                    Value::Null
                } else {
                    self.ensure_thread(id, window, cx)
                        .context("Cannot open thread")?
                        .read(cx)
                        .mobile_rows(b["cards"] == true)
                };
                // Where each stands in the sidebar: the sessions open there, and the pinned projects.
                let open = self.open_sessions().iter().map(|(_, t)| t.id.clone()).collect::<Vec<_>>();
                let pins = self.pinned_projects(cx);
                let projects=self.state.projects.iter().map(|p|{
                    let threads=p.threads.iter().map(|t|{
                        let live=self.threads.get(&t.id).map(|a|a.read(cx));
                        json!({"id":t.id,"title":t.title.as_deref().unwrap_or("New thread"),"agent":t.agent.label(),"archived":t.archived,
                            "open":open.iter().position(|id| *id == t.id),
                            "busy":live.is_some_and(|a|a.status!=crate::thread::Status::Idle),
                            "background":live.is_some_and(|a|a.runs_in_background()),"unseen":t.unseen.is_some(),
                            "event":self.mobile_event(&t.id,cx)})
                    }).collect::<Vec<_>>();
                    json!({"id":p.id,"name":p.name,"pin":pins.iter().position(|id| *id == p.id),"threads":threads})
                }).collect::<Vec<_>>();
                let prompts = json!(self.mobile_prompts(cx));
                let mut reply =
                    crate::mobile_sync::snapshot(&mut self.mobile_sent, json!(projects), detail, prompts, b);
                reply["windowed"] = json!(cx.graphical_environment().is_some());
                return Ok(reply);
            }
            "terminal" | "type" | "spawn" => {
                let panes = self.project_panes(project, None, window, cx).context("Unknown project")?;
                let terminal = if op == "spawn" {
                    panes.update(cx, |p, cx| p.new_project_terminal(window, cx))
                } else {
                    panes.read(cx).any_terminal()
                };
                let Some(terminal) = terminal else {
                    ensure!(op == "terminal", "Terminal unavailable");
                    let mut reply = json!({"items":[]});
                    reply["tag"] = json!(crate::mobile_sync::tag(&reply));
                    return Ok(reply);
                };
                let target = terminal.entity_id().to_string();
                let term = terminal.read(cx);
                if op == "type" {
                    ensure!(b["target"] == target && !term.job_finished(), "Terminal changed or exited");
                    term.type_text(b["text"].as_str().context("Missing input")?);
                }
                let mut reply = json!({"target":target,"items":[{"title":term.title().unwrap_or("Shell"),"body":term.job_output()}]});
                reply["tag"] = json!(crate::mobile_sync::tag(&reply));
                return Ok(reply);
            }
            "notes" | "note" => {
                ensure!(self.notes.read(cx).book(project).is_some_and(|b| b.notes_enabled), "Project notes are off");
                let p = self.state.project(project).context("Unknown project")?;
                if op == "note" {
                    ensure!(!text.is_empty(), "Missing note");
                    let (title, body) = text.split_once('\n').unwrap_or((text, ""));
                    self.notes
                        .update(cx, |notes, cx| {
                            notes.edit(
                                project,
                                &p.name,
                                &p.path,
                                |book| {
                                    book.add(crate::notes::NewNote {
                                        title: title.into(),
                                        body: body.into(),
                                        author: Default::default(),
                                        kind: Default::default(),
                                        source: None,
                                    })
                                },
                                cx,
                            )
                        })
                        .context("Cannot save note")?;
                }
                let items = self
                    .notes
                    .read(cx)
                    .book(project)
                    .into_iter()
                    .flat_map(|book| book.notes.iter().rev())
                    .map(|n| json!({"title":format!("#{} {} · {}",n.number,n.title,n.status.name()),"body":n.body}))
                    .collect::<Vec<_>>();
                return Ok(json!({"items":items}));
            }
            "archive" => {
                ensure!(self.state.thread(id).is_some(), "Unknown thread");
                self.set_archived(id, b["archived"].as_bool().context("Missing archive state")?, window, cx);
            }
            "close" => {
                ensure!(self.state.thread(id).is_some(), "Unknown thread");
                self.close_session(id, window, cx);
            }
            "add" => {
                let path = store::expand_tilde(text, &self.home);
                ensure!(path.is_absolute() && path.is_dir(), "Enter an existing absolute directory on this host");
                let project = self.add_project_with_defaults(&path.canonicalize()?, cx);
                self.bring_back_notes(&project, cx);
                self.find_icons(cx);
                self.check_dirty(cx);
                self.save();
                cx.notify();
            }
            "new" => {
                let thread = self.mobile_new_thread(project, b["agent"].as_str())?;
                self.keep_open(&thread);
                self.save();
                cx.notify();
                return Ok(json!({"thread":thread}));
            }
            op if super::mobile_notes::NOTEBOOK_OPS.contains(&op) => {
                let reply = self.mobile_notebook(op, b, window, cx);
                cx.notify();
                return reply;
            }
            "rename" => {
                ensure!(self.state.thread(id).is_some() && !text.is_empty(), "Missing thread or title");
                self.rename_thread(id, text, cx)
            }
            "model" | "effort" | "send" | "stop" | "answer" => {
                let view = self.ensure_thread(id, window, cx).context("Unknown thread")?;
                view.update(cx, |v, cx| v.mobile_action(op, text, b, cx))?;
            }
            _ => anyhow::bail!("Unsupported operation"),
        }
        Ok(json!({}))
    }
}
