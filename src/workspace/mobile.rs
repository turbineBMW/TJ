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

    /// Every thread with an event and every password prompt, for the relay. It sees these
    /// unsealed, so they hold no text. A prompt's thread is empty when no agent of TJ's caused it.
    pub(crate) fn mobile_alerts(&self, cx: &App) -> Vec<Value> {
        let threads = self.state.projects.iter().flat_map(|p| &p.threads);
        let prompts = self.askpass.iter().map(|p| json!({"thread":p["thread"],"kind":"askpass","key":p["id"]}));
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
                    self.ensure_thread(id, window, cx).context("Cannot open thread")?.read(cx).mobile_rows()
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
                            "event":self.mobile_event(&t.id,cx)})
                    }).collect::<Vec<_>>();
                    json!({"id":p.id,"name":p.name,"pin":pins.iter().position(|id| *id == p.id),"threads":threads})
                }).collect::<Vec<_>>();
                let mut reply = snapshot(json!(projects), detail, b, cx.graphical_environment().is_some());
                reply["askpass"] = json!(self.askpass);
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
                    return Ok(json!({"items":[]}));
                };
                let target = terminal.entity_id().to_string();
                let term = terminal.read(cx);
                if op == "type" {
                    ensure!(b["target"] == target && !term.job_finished(), "Terminal changed or exited");
                    term.type_text(b["text"].as_str().context("Missing input")?);
                }
                return Ok(
                    json!({"target":target,"items":[{"title":term.title().unwrap_or("Shell"),"body":term.job_output()}]}),
                );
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

/// A short digest of a snapshot part. The phone sends back the tags it holds and gets only the
/// parts that changed, so polling an idle thread costs a few hundred bytes instead of up to 100 KB.
fn tag(value: &Value) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(value.to_string());
    digest[..12].iter().map(|b| format!("{b:02x}")).collect()
}

/// Builds the snapshot reply. Older phones send no tags and always get every part.
fn snapshot(projects: Value, detail: Value, b: &Value, windowed: bool) -> Value {
    let projects_tag = tag(&projects);
    let detail_tag = tag(&detail);
    let mut reply = json!({"windowed":windowed,"tag":projects_tag,"detail_tag":detail_tag});
    if b["have"] == projects_tag {
        reply["same"] = json!(true);
    } else {
        reply["projects"] = projects;
    }
    if b["have_detail"] == detail_tag {
        reply["detail_same"] = json!(true);
    } else {
        reply["detail"] = detail;
    }
    reply
}

#[cfg(test)]
mod tests {
    use super::{json, snapshot};

    #[test]
    fn snapshot_omits_parts_the_phone_already_has() {
        let projects = json!([{"id":"p","threads":[]}]);
        let detail = json!({"rows":[{"role":"You","text":"hi"}]});
        let full = snapshot(projects.clone(), detail.clone(), &json!({"op":"snapshot"}), false);
        assert_eq!(full["projects"], projects);
        assert_eq!(full["detail"], detail);
        assert!(full.get("same").is_none() && full.get("detail_same").is_none());

        let have = json!({"have":full["tag"],"have_detail":full["detail_tag"]});
        let short = snapshot(projects.clone(), detail, &have, false);
        assert!(short.get("projects").is_none() && short.get("detail").is_none());
        assert_eq!(short["same"], true);
        assert_eq!(short["detail_same"], true);

        let changed = snapshot(projects, json!({"rows":[]}), &have, false);
        assert_eq!(changed["same"], true);
        assert_eq!(changed["detail"], json!({"rows":[]}));
    }
}
