//! The phone's Notes and Other repos pages, and the UI-thread parts of its GitHub page: the
//! project's notebook, the pull requests it sent elsewhere, the account and merge choices, and
//! sending a Fix or Address prompt to an agent.

use super::*;
use crate::notes::{Kind, NewNote, Note, NoteStatus, Notebook};
use crate::tracked::{Fresh, PrStatus, TrackedPr};
use anyhow::{Context as _, Result, bail, ensure};
use serde_json::{Value, json};

/// Notebook operations, answered on the UI thread.
pub(crate) const NOTEBOOK_OPS: &[&str] = &[
    "notebook",
    "note_add",
    "note_edit",
    "note_status",
    "note_delete",
    "note_work",
    "notes_on",
    "notes_adopt",
    "notes_discard",
    "tracked",
    "track",
    "tracked_status",
    "tracked_note",
    "untrack",
];

/// The ones that only read.
pub(crate) const NOTEBOOK_READS: &[&str] = &["notebook", "tracked"];

impl Workspace {
    /// Change the project's notebook, saving it, or say why it couldn't be saved.
    fn mobile_edit<R>(
        &mut self,
        project: &store::Project,
        change: impl FnOnce(&mut Notebook) -> R,
        cx: &mut App,
    ) -> Result<R> {
        let (id, name, path) = (project.id.clone(), project.name.clone(), project.path.clone());
        let notes = self.notes.clone();
        match notes.update(cx, |n, cx| n.edit(&id, &name, &path, change, cx)) {
            Some(result) => Ok(result),
            None => bail!("{}", notes.read(cx).error.clone().unwrap_or_else(|| "Cannot save notes".into())),
        }
    }

    fn mobile_thread_title(&self, thread: Option<&String>) -> Option<String> {
        let (_, meta) = self.state.thread(thread?)?;
        Some(meta.title.clone().unwrap_or_else(|| "New thread".into()))
    }

    fn note_json(&self, n: &Note) -> Value {
        let source = n.source.as_ref().map(|s| {
            json!({
                "thread": s.thread,
                "thread_title": self.mobile_thread_title(s.thread.as_ref()),
                "prompt": s.prompt,
                "branch": s.branch,
                "commit": s.commit,
            })
        });
        json!({
            "number": n.number,
            "title": n.title,
            "body": n.body,
            "kind": n.kind.name(),
            "status": n.status.name(),
            "author": match n.author { crate::notes::Author::User => "user", crate::notes::Author::Agent => "agent" },
            "created": n.created,
            "updated": n.updated,
            "resolution": n.resolution,
            "source": source,
            "work_thread": n.work_thread,
            "work_thread_title": self.mobile_thread_title(n.work_thread.as_ref()),
        })
    }

    fn notebook_json(&self, project_id: &str, cx: &App) -> Value {
        let store = self.notes.read(cx);
        let book = store.book(project_id);
        let enabled = book.is_some_and(|b| b.notes_enabled);
        let mut notes: Vec<&Note> = book.filter(|_| enabled).map(|b| b.notes.iter().collect()).unwrap_or_default();
        notes.sort_by_key(|n| std::cmp::Reverse((n.created, n.number)));
        let live: Vec<&str> = self.state.projects.iter().map(|p| p.id.as_str()).collect();
        let orphans = store
            .orphans(&live)
            .into_iter()
            .map(|(id, b)| {
                json!({"id": id, "name": b.project_name, "path": b.project_path, "notes": b.notes.len(), "prs": b.prs.len()})
            })
            .collect::<Vec<_>>();
        json!({
            "enabled": enabled,
            "notes": notes.into_iter().map(|n| self.note_json(n)).collect::<Vec<_>>(),
            "orphans": orphans,
        })
    }

    fn tracked_json(&self, project_id: &str, cx: &App) -> Value {
        let mut prs: Vec<TrackedPr> = self.notes.read(cx).book(project_id).map(|b| b.prs.clone()).unwrap_or_default();
        prs.sort_by_key(|p| (!p.status.is_active(), std::cmp::Reverse(p.added)));
        let prs = prs
            .iter()
            .map(|p| {
                let thread = p.source.as_ref().and_then(|s| s.thread.clone());
                json!({
                    "url": p.url,
                    "forge": serde_json::to_value(p.forge).unwrap_or(Value::Null),
                    "forge_label": p.forge.label(),
                    "repo": p.repo,
                    "number": p.number,
                    "reference": p.reference(),
                    "title": p.display_title(),
                    "status": p.status.name(),
                    "status_label": p.status.label(),
                    "checks": serde_json::to_value(p.checks).unwrap_or(Value::Null),
                    "checks_label": p.checks.label(),
                    "review": serde_json::to_value(p.review).unwrap_or(Value::Null),
                    "review_label": p.review.label(),
                    "author": p.author,
                    "head": p.head,
                    "base": p.base,
                    "folder": p.folder,
                    "note": p.note,
                    "thread_title": self.mobile_thread_title(thread.as_ref()),
                    "thread": thread,
                    "added_by": match p.added_by { crate::notes::Author::User => "user", crate::notes::Author::Agent => "agent" },
                    "added": p.added,
                    "changed": p.changed,
                    "checked": p.checked,
                    "error": p.error,
                })
            })
            .collect::<Vec<_>>();
        json!({ "prs": prs })
    }

    /// The phone's notebook and tracked pull request operations ([`NOTEBOOK_OPS`]).
    pub(crate) fn mobile_notebook(
        &mut self,
        op: &str,
        b: &Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<Value> {
        let project = self.mobile_project(b)?;
        let enabled = || self.notes.read(cx).book(&project.id).is_some_and(|b| b.notes_enabled);
        let note_number = || b["number"].as_u64().context("Missing note number");
        let kind = || match b["kind"].as_str() {
            None | Some("") => Ok(Kind::default()),
            Some(k) => Kind::parse(k).context("Unknown note kind"),
        };
        let title = || {
            let title = b["title"].as_str().unwrap_or_default().trim().replace('\n', " ");
            ensure!(!title.is_empty(), "Give the note a title");
            Ok(title)
        };
        let body = b["body"].as_str().unwrap_or_default().trim().to_string();
        let url = b["url"].as_str().unwrap_or_default();
        let mut reply = json!({});
        match op {
            "notebook" | "tracked" => {}
            "note_add" => {
                ensure!(enabled(), "Project notes are off");
                let (title, kind) = (title()?, kind()?);
                let (branch, commit) = crate::notes::git_state(&project.path);
                let source = crate::notes::Source { thread: None, prompt: None, branch, commit };
                let new = NewNote { title, body, kind, author: Default::default(), source: Some(source) };
                reply["number"] = json!(self.mobile_edit(&project, |book| book.add(new), cx)?);
            }
            "note_edit" => {
                ensure!(enabled(), "Project notes are off");
                let (number, title, kind) = (note_number()?, title()?, kind()?);
                self.mobile_edit(
                    &project,
                    |book| {
                        let note = book.get_mut(number).context("That note is gone")?;
                        (note.title, note.body, note.kind) = (title, body, kind);
                        note.updated = store::now();
                        anyhow::Ok(())
                    },
                    cx,
                )??;
            }
            "note_status" => {
                ensure!(enabled(), "Project notes are off");
                let number = note_number()?;
                let status = NoteStatus::parse(b["status"].as_str().unwrap_or_default()).context("Unknown status")?;
                let resolution = b["resolution"].as_str().map(str::trim).filter(|r| !r.is_empty()).map(str::to_owned);
                self.mobile_edit(
                    &project,
                    |book| {
                        let note = book.get_mut(number).context("That note is gone")?;
                        note.status = status;
                        if status == NoteStatus::Done {
                            note.resolution = resolution.or(note.resolution.take());
                        }
                        note.updated = store::now();
                        anyhow::Ok(())
                    },
                    cx,
                )??;
            }
            "note_delete" => {
                let number = note_number()?;
                self.mobile_edit(&project, |book| book.remove(number), cx)?.context("That note is gone")?;
            }
            "note_work" => {
                ensure!(enabled(), "Project notes are off");
                let number = note_number()?;
                let note = self.notes.read(cx).book(&project.id).and_then(|b| b.get(number)).cloned();
                let note = note.context("That note is gone")?;
                ensure!(note.status != NoteStatus::Done, "That note is done");
                let thread = self.mobile_start_thread(&project.id, &crate::notes::work_prompt(&note), b, window, cx)?;
                let id = thread.clone();
                self.mobile_edit(
                    &project,
                    |book| {
                        if let Some(note) = book.get_mut(number) {
                            note.status = NoteStatus::Doing;
                            note.work_thread = Some(id);
                            note.updated = store::now();
                        }
                    },
                    cx,
                )?;
                reply["thread"] = json!(thread);
            }
            "notes_on" => {
                if b["enabled"].as_bool().context("Missing enabled")? {
                    self.mobile_edit(&project, |book| book.notes_enabled = true, cx)?;
                } else {
                    self.mobile_edit(&project, Notebook::delete_and_disable, cx)?;
                }
            }
            "notes_adopt" | "notes_discard" => {
                let from = b["from"].as_str().unwrap_or_default();
                let live: Vec<&str> = self.state.projects.iter().map(|p| p.id.as_str()).collect();
                ensure!(
                    self.notes.read(cx).orphans(&live).iter().any(|(id, _)| *id == from),
                    "Those notes aren't from a removed project"
                );
                self.notes.update(cx, |n, cx| {
                    // Only a problem from this change counts.
                    n.error = None;
                    if op == "notes_adopt" {
                        n.merge_into(from, &project.id, &project.name, &project.path, cx)
                    } else {
                        n.delete_book(from, cx)
                    }
                });
                if let Some(err) = self.notes.read(cx).error.clone() {
                    bail!("{err}")
                }
            }
            "track" => {
                let mut pr =
                    TrackedPr::new(url, crate::notes::Author::User).context("That isn't a web address (https://…)")?;
                pr.note = b["note"].as_str().unwrap_or_default().trim().to_string();
                if !self.mobile_edit(&project, |book| book.track(pr), cx)? {
                    reply["message"] = json!("Already tracked");
                }
            }
            "tracked_status" => {
                let status = PrStatus::parse(b["status"].as_str().unwrap_or_default()).context("Unknown status")?;
                self.mobile_edit(&project, |book| book.tracked_mut(url).map(|p| p.status = status), cx)?
                    .context("That pull request isn't tracked")?;
            }
            "tracked_note" => {
                let note = b["text"].as_str().unwrap_or_default().trim().to_string();
                self.mobile_edit(&project, |book| book.tracked_mut(url).map(|p| p.note = note), cx)?
                    .context("That pull request isn't tracked")?;
            }
            "untrack" => {
                self.mobile_edit(&project, |book| book.untrack(url), cx)?.context("That pull request isn't tracked")?;
            }
            _ => bail!("Unsupported operation"),
        }
        let data = if matches!(op, "tracked" | "track" | "tracked_status" | "tracked_note" | "untrack") {
            self.tracked_json(&project.id, cx)
        } else {
            self.notebook_json(&project.id, cx)
        };
        let Value::Object(fields) = data else { unreachable!() };
        reply.as_object_mut().unwrap().extend(fields);
        Ok(reply)
    }

    /// Before a GitHub request runs in the background: save what it changes in the project's
    /// settings, and return the project and, for `tracked_refresh`, the pull requests to read.
    pub(crate) fn mobile_github_prepare(&mut self, b: &Value, cx: &App) -> Result<(store::Project, Vec<TrackedPr>)> {
        let op = b["op"].as_str().unwrap_or_default();
        let id = self.mobile_project(b)?.id;
        let mut changed = false;
        if let Some(project) = self.state.project_mut(&id) {
            match op {
                "gh_account" => {
                    project.github_account = b["login"].as_str().filter(|l| !l.is_empty()).map(str::to_owned);
                    changed = true;
                }
                "pr_merge" => {
                    if let Some(method) = crate::mobile_github::requested_merge_method(b) {
                        project.github_merge_method = Some(method);
                    }
                    if let Some(tidy) = b["tidy"].as_bool() {
                        project.github_pull_after_merge = tidy;
                    }
                    changed = true;
                }
                _ => {}
            }
        }
        if changed {
            self.save();
        }
        let project = self.mobile_project(b)?;
        let tracked = if op == "tracked_refresh" {
            let url = b["url"].as_str().filter(|u| !u.is_empty()).map(crate::tracked::parse_url);
            let book = self.notes.read(cx).book(&project.id);
            let prs: Vec<TrackedPr> = book
                .into_iter()
                .flat_map(|b| b.prs.iter())
                .filter(|p| p.forge.refreshes())
                .filter(|p| match &url {
                    Some(link) => link.as_ref().is_some_and(|l| l.url == p.url),
                    None => true,
                })
                .cloned()
                .collect();
            ensure!(!prs.is_empty() || url.is_none(), "TJ can't read that one; set its state by hand");
            prs
        } else {
            Vec::new()
        };
        Ok((project, tracked))
    }

    /// Save what the tracked pull requests' hosts said, and reply with the list.
    pub(crate) fn mobile_tracked_apply(
        &mut self,
        b: &Value,
        results: Vec<(String, Result<Option<Fresh>>)>,
        cx: &mut Context<Self>,
    ) -> Result<Value> {
        let project = self.mobile_project(b)?;
        self.mobile_edit(
            &project,
            |book| {
                for (url, result) in results {
                    let Some(pr) = book.tracked_mut(&url) else { continue };
                    match result {
                        Ok(Some(fresh)) => pr.apply(fresh),
                        Ok(None) => {}
                        Err(err) => pr.failed(format!("{err:#}")),
                    }
                }
            },
            cx,
        )?;
        Ok(self.tracked_json(&project.id, cx))
    }

    /// A new thread in the project, with `agent` or the project's default.
    pub(crate) fn mobile_new_thread(&mut self, project: &str, agent: Option<&str>) -> Result<String> {
        let agent = match agent {
            Some("Claude") => Some(AgentKind::Claude),
            Some("Codex") => Some(AgentKind::Codex),
            Some("Antigravity") => Some(AgentKind::Antigravity),
            None | Some("Default") | Some("") => None,
            _ => bail!("Unknown agent"),
        };
        let thread = self.state.new_thread(project).context("Unknown project")?;
        if let Some(agent) = agent {
            self.state.thread_mut(&thread).context("Missing new thread")?.agent = agent;
        }
        self.save();
        Ok(thread)
    }

    /// A new thread in the project, with the agent `b` asks for, that `text` is sent to. When it
    /// can't be sent, the thread goes again, so a retry doesn't leave empty threads behind.
    fn mobile_start_thread(
        &mut self,
        project: &str,
        text: &str,
        b: &Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<String> {
        let thread = self.mobile_new_thread(project, b["agent"].as_str())?;
        if let Err(err) = self.mobile_send_to(&thread, text, b, window, cx) {
            self.delete_thread(&thread, window, cx);
            return Err(err);
        }
        Ok(thread)
    }

    fn mobile_send_to(
        &mut self,
        thread: &str,
        text: &str,
        b: &Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let view = self.ensure_thread(thread, window, cx).context("Cannot open thread")?;
        view.update(cx, |v, cx| v.mobile_action("send", text, b, cx))?;
        cx.notify();
        Ok(())
    }

    /// Send a Fix or Address prompt to the thread `to` names, or to a new one.
    pub(crate) fn mobile_send_fix(
        &mut self,
        b: &Value,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<Value> {
        let project = self.mobile_project(b)?;
        let to = b["to"].as_str().unwrap_or_default();
        let thread = if to.is_empty() {
            self.mobile_start_thread(&project.id, text, b, window, cx)?
        } else {
            ensure!(project.threads.iter().any(|t| t.id == to), "That thread isn't in this project");
            self.mobile_send_to(to, text, b, window, cx)?;
            to.to_owned()
        };
        Ok(json!({ "thread": thread, "message": "Sent to the agent." }))
    }
}
