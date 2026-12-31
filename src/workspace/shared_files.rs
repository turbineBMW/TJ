//! Warning when two open threads edit the same file and neither edit is committed: one could
//! undo the other's work, or commit it as its own. TJ remembers when each thread last edited each
//! file ([`crate::store::State::edits`]) and asks Git whether that's been committed since. Threads
//! in worktrees of their own edit different files, so they never share one.
use super::Workspace;
use crate::{
    changes,
    thread::{SharedFile, ThreadEdited},
};
use gpui_kit::*;
use std::{
    collections::BTreeSet,
    path::{Component, Path, PathBuf},
};

/// Files listed in a session's tooltip.
const FILES_IN_TIP: usize = 8;

/// The files a session shares with others: each with the names of those.
#[derive(Debug, PartialEq)]
pub(super) struct SharedFiles(Vec<(PathBuf, Vec<String>)>);

impl SharedFiles {
    /// "parser.rs · also in “Fix login”"
    pub fn line(&self) -> String {
        let files = match self.0.as_slice() {
            [(file, _)] => name(file),
            files => format!("{} files", files.len()),
        };
        let others: BTreeSet<&String> = self.0.iter().flat_map(|(_, with)| with).collect();
        format!("{files} · also in {}", sentence(&others.into_iter().cloned().collect::<Vec<_>>()))
    }

    pub fn tip(&self, project: &Path) -> String {
        let mut tip = "\n\nNot committed, and also changed by another session:".to_owned();
        for (file, with) in self.0.iter().take(FILES_IN_TIP) {
            let file = file.strip_prefix(project).unwrap_or(file).display();
            tip.push_str(&format!("\n{file}: {}", sentence(with)));
        }
        if self.0.len() > FILES_IN_TIP {
            tip.push_str(&format!("\nand {} more", self.0.len() - FILES_IN_TIP));
        }
        tip
    }
}

fn name(file: &Path) -> String {
    file.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

fn sentence(titles: &[String]) -> String {
    match titles {
        [one] => format!("“{one}”"),
        [one, two] => format!("“{one}” and “{two}”"),
        many => format!("{} other sessions", many.len()),
    }
}

/// The same path however an agent wrote it. Doesn't look at the disk: the file may not exist yet.
fn full_path(folder: &Path, path: &str) -> PathBuf {
    let mut full = PathBuf::new();
    for part in folder.join(path).components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                full.pop();
            }
            part => full.push(part),
        }
    }
    full
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

impl Workspace {
    /// The other open sessions with uncommitted edits in `file`. A closed one is done with.
    fn others_in(&self, file: &Path, thread_id: &str) -> Vec<String> {
        let Some(edits) = self.state.edits.get(file) else { return Vec::new() };
        let open = self.open_sessions();
        open.into_iter()
            .filter(|(_, t)| t.id != thread_id && edits.contains_key(&t.id))
            .map(|(_, t)| t.title.clone().unwrap_or_else(|| "New thread".into()))
            .collect()
    }

    pub(super) fn shared_files(&self, thread_id: &str) -> Option<SharedFiles> {
        let mine = self.state.edits.iter().filter(|(_, who)| who.len() > 1 && who.contains_key(thread_id));
        let files: Vec<_> = mine
            .map(|(file, _)| (file.clone(), self.others_in(file, thread_id)))
            .filter(|(_, with)| !with.is_empty())
            .collect();
        (!files.is_empty()).then_some(SharedFiles(files))
    }

    pub(super) fn thread_edited(&mut self, thread_id: &str, event: &ThreadEdited, cx: &mut Context<Self>) {
        let Some((project, _)) = self.state.thread(thread_id) else { return };
        let file = full_path(&project.path, &event.path);
        let worktree = self.git_checkout(&project.id).0;
        if event.done {
            // Saved with the rest when the turn ends.
            self.state.edits.entry(file.clone()).or_default().insert(thread_id.to_owned(), now_ms());
        }
        let key = (thread_id.to_owned(), file.clone());
        if self.shared_warned.contains(&key) || self.others_in(&file, thread_id).is_empty() {
            return;
        }
        // The other edit may have been committed since.
        let (call, checked) = (event.call.clone(), self.compare_with_git(vec![file.clone()], cx));
        cx.spawn(async move |this, cx| {
            checked.await;
            let _ = this.update(cx, |this: &mut Workspace, cx| {
                let others = this.others_in(&file, &key.0);
                if others.is_empty() || this.shared_warned.contains(&key) {
                    return;
                }
                if let Some(thread) = this.threads.get(&key.0).cloned() {
                    let shared = SharedFile { file: name(&file), with: sentence(&others), worktree };
                    thread.update(cx, |t, cx| t.warn_shared(&call, shared, cx));
                }
                this.shared_warned.insert(key);
            });
        })
        .detach();
    }

    /// See, now that Git may have changed, whether files that threads share are committed. The
    /// first time, this looks at every edit saved by an earlier run.
    pub(super) fn check_edits(&mut self, cx: &mut Context<Self>) {
        let all = !std::mem::replace(&mut self.edits_checked, true);
        let files = self.state.edits.iter().filter(|(_, who)| all || who.len() > 1);
        let files: Vec<PathBuf> = files.map(|(file, _)| file.clone()).collect();
        if !files.is_empty() {
            self.compare_with_git(files, cx).detach();
        }
    }

    /// Forget edits that were committed or undone.
    fn compare_with_git(&self, files: Vec<PathBuf>, cx: &mut Context<Self>) -> Task<()> {
        let started = now_ms();
        let files: Vec<(PathBuf, u64)> = files
            .into_iter()
            .map(|file| {
                let oldest = self.state.edits.get(&file).and_then(|who| who.values().min().copied());
                (file, oldest.unwrap_or(started) / 1000)
            })
            .collect();
        cx.spawn(async move |this, cx| {
            let found = cx.background_executor().spawn(async move {
                let ask = |(file, since): (PathBuf, u64)| {
                    let committed = changes::uncommitted(&file, since);
                    (file, committed)
                };
                files.into_iter().map(ask).collect::<Vec<_>>()
            });
            let found = found.await;
            let _ = this.update(cx, |this: &mut Workspace, cx| {
                for (file, committed) in found {
                    this.drop_committed(&file, committed, started);
                }
                cx.notify();
            });
        })
    }

    /// `committed` is what [`changes::uncommitted`] said of `file`, asked at `asked`.
    fn drop_committed(&mut self, file: &Path, committed: Option<u64>, asked: u64) {
        let Some(who) = self.state.edits.get_mut(file) else { return };
        // An edit made while Git was being asked isn't in its answer.
        who.retain(|_, at| *at >= asked || committed.is_some_and(|commit| *at / 1000 > commit));
        who.retain(|id, _| self.state.projects.iter().any(|p| p.threads.iter().any(|t| t.id == *id)));
        if who.is_empty() {
            self.state.edits.remove(file);
        }
        let mut warned = std::mem::take(&mut self.shared_warned);
        warned.retain(|(id, warned)| warned != file || !self.others_in(file, id).is_empty());
        self.shared_warned = warned;
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{open_quiet, settle, test_repo};
    use super::{SharedFiles, Workspace, full_path, sentence};
    use crate::{agent::AgentEvent, store::State, thread::SharedFile};
    use gpui_kit::{
        Entity, SharedString, TestAppContext, VisualTestContext, component::WindowExt as _, test::TestWindowExt as _,
    };
    use serde_json::json;
    use std::path::Path;

    type Window = VisualTestContext;

    /// A second session beside the first, both with a name so neither goes when it's left.
    fn two_sessions(workspace: &Entity<Workspace>, cx: &mut Window) -> (String, String) {
        let first = workspace.read_with(cx, |w, _| w.active.clone().unwrap());
        name_it(workspace, &first, "Fix login", cx);
        let project = workspace.read_with(cx, |w, _| w.state.projects[0].id.clone());
        workspace.update_in(cx, |w, window, cx| w.new_thread(&project, window, cx));
        let second = workspace.read_with(cx, |w, _| w.active.clone().unwrap());
        name_it(workspace, &second, "Tidy up", cx);
        (first, second)
    }

    fn name_it(workspace: &Entity<Workspace>, id: &str, title: &str, cx: &mut Window) {
        workspace.update(cx, |w, cx| {
            w.state.thread_mut(id).unwrap().title = Some(title.into());
            w.threads[id].clone().update(cx, |t, _| t.title = Some(title.into()));
        });
    }

    fn send(workspace: &Entity<Workspace>, id: &str, event: AgentEvent, cx: &mut Window) {
        workspace.read_with(cx, |w, _| w.threads[id].clone()).update(cx, |t, cx| t.handle(event, cx));
        settle(cx);
    }

    fn begin(workspace: &Entity<Workspace>, id: &str, call: &str, path: &str, cx: &mut Window) {
        let input = json!({ "file_path": path, "old_string": "a", "new_string": "b" });
        send(workspace, id, AgentEvent::ToolStarted { id: call.into(), name: "Edit".into(), input }, cx);
    }

    fn end(workspace: &Entity<Workspace>, id: &str, call: &str, is_error: bool, cx: &mut Window) {
        let (output, images) = (String::new(), Vec::new());
        send(workspace, id, AgentEvent::ToolFinished { id: call.into(), output, is_error, images, took_ms: None }, cx);
    }

    fn line(workspace: &Entity<Workspace>, id: &str, cx: &mut Window) -> Option<String> {
        workspace.read_with(cx, |w, _| w.shared_files(id).map(|s| s.line()))
    }

    fn warned(workspace: &Entity<Workspace>, id: &str, call: &str, cx: &mut Window) -> Option<SharedFile> {
        workspace.read_with(cx, |w, cx| w.threads[id].read(cx).shared_file(call))
    }

    #[gpui_kit::test]
    fn two_sessions_editing_an_uncommitted_file_are_warned_until_it_is_committed(cx: &mut TestAppContext) {
        let (window, workspace, paths, dir) = open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let git = test_repo(&dir);
        std::fs::write(dir.join("parser.rs"), "one\n").unwrap();
        git(&["add", "-A"]);
        // Git's clock counts in seconds, so an edit made in the same one would look committed.
        let mut commit = std::process::Command::new("git");
        commit.current_dir(&dir).env("GIT_COMMITTER_DATE", "@1700000000 +0000").args(["commit", "-qm", "start"]);
        assert!(commit.status().unwrap().success());
        let (first, second) = two_sessions(&workspace, cx);
        let absolute = dir.join("parser.rs").display().to_string();

        begin(&workspace, &first, "a1", &absolute, cx);
        std::fs::write(dir.join("parser.rs"), "two\n").unwrap();
        end(&workspace, &first, "a1", false, cx);
        assert_eq!(warned(&workspace, &first, "a1", cx), None, "only one session edits it");
        assert_eq!(line(&workspace, &first, cx), None);

        // The card warns before the edit is made; the sidebar once it is. A failed one isn't.
        begin(&workspace, &second, "b1", "./parser.rs", cx);
        let card = warned(&workspace, &second, "b1", cx).unwrap();
        assert_eq!(card, SharedFile { file: "parser.rs".into(), with: "“Fix login”".into(), worktree: true });
        end(&workspace, &second, "b1", true, cx);
        assert_eq!(line(&workspace, &second, cx), None);
        begin(&workspace, &second, "b2", "parser.rs", cx);
        end(&workspace, &second, "b2", false, cx);
        assert_eq!(warned(&workspace, &second, "b2", cx), None, "said once");
        assert_eq!(line(&workspace, &second, cx).unwrap(), "parser.rs · also in “Fix login”");
        assert_eq!(line(&workspace, &first, cx).unwrap(), "parser.rs · also in “Tidy up”");
        for id in [&first, &second] {
            assert!(cx.debug_bounds(Box::leak(format!("session-shared-{id}").into_boxed_str())).is_some());
        }

        // The button leads to the new worktree.
        assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));
        cx.update(|window, cx| window.click(SharedString::from("shared-worktree-0"), cx));
        settle(cx);
        assert!(cx.update(|window, cx| window.has_active_dialog(cx)));

        // A restart remembers it.
        workspace.update(cx, |w, _| w.save());
        assert_eq!(State::load(&paths).unwrap().edits.values().next().unwrap().len(), 2);

        // A closed session is done with; reopened, it counts again.
        workspace.update_in(cx, |w, window, cx| w.close_session(&first, window, cx));
        assert_eq!(line(&workspace, &second, cx), None);
        workspace.update_in(cx, |w, window, cx| w.open_thread(&first, window, cx));
        assert!(line(&workspace, &second, cx).is_some());

        // Unrelated Git news changes nothing. The commit ends it.
        workspace.update(cx, |w, cx| w.check_edits(cx));
        settle(cx);
        assert!(line(&workspace, &second, cx).is_some());
        git(&["commit", "-qam", "both"]);
        workspace.update(cx, |w, cx| w.check_edits(cx));
        settle(cx);
        assert_eq!((line(&workspace, &first, cx), line(&workspace, &second, cx)), (None, None));
        assert!(workspace.read_with(cx, |w, _| w.state.edits.is_empty() && w.shared_warned.is_empty()));
    }

    #[gpui_kit::test]
    fn an_edit_committed_since_is_no_reason_to_warn(cx: &mut TestAppContext) {
        let (window, workspace, _, dir) = open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let git = test_repo(&dir);
        let (first, second) = two_sessions(&workspace, cx);
        begin(&workspace, &first, "a1", "parser.rs", cx);
        std::fs::write(dir.join("parser.rs"), "one\n").unwrap();
        end(&workspace, &first, "a1", false, cx);
        git(&["add", "-A"]);
        git(&["commit", "-qm", "the first session's"]);
        // Changed again, by hand, before TJ looks.
        std::fs::write(dir.join("parser.rs"), "two\n").unwrap();
        begin(&workspace, &second, "b1", "parser.rs", cx);
        assert_eq!(warned(&workspace, &second, "b1", cx), None);
        end(&workspace, &second, "b1", false, cx);
        assert_eq!(line(&workspace, &second, cx), None);
    }

    #[gpui_kit::test]
    fn a_subagents_edits_count_as_its_sessions(cx: &mut TestAppContext) {
        let (window, workspace, _, dir) = open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let _git = test_repo(&dir);
        std::fs::write(dir.join("parser.rs"), "one\n").unwrap();
        let (first, second) = two_sessions(&workspace, cx);
        begin(&workspace, &first, "a1", "parser.rs", cx);
        end(&workspace, &first, "a1", false, cx);
        let input = json!({ "description": "Look around", "prompt": "Go" });
        send(&workspace, &second, AgentEvent::ToolStarted { id: "s".into(), name: "Agent".into(), input }, cx);
        let input = json!({ "file_path": dir.join("parser.rs"), "content": "two" });
        let edit = AgentEvent::SubagentTool { tool_use_id: "s".into(), name: "Write".into(), input };
        send(&workspace, &second, edit, cx);
        assert_eq!(warned(&workspace, &second, "s", cx).unwrap().with, "“Fix login”");
        assert!(line(&workspace, &first, cx).is_some());
    }

    #[test]
    fn names_files_and_sessions() {
        let titles = |t: &[&str]| t.iter().map(|t| t.to_string()).collect::<Vec<_>>();
        let shared = SharedFiles(vec![("/p/src/a.rs".into(), titles(&["B", "C"])), ("/p/b.rs".into(), titles(&["B"]))]);
        assert_eq!(shared.line(), "2 files · also in “B” and “C”");
        assert!(shared.tip(Path::new("/p")).ends_with("\nsrc/a.rs: “B” and “C”\nb.rs: “B”"));
        assert_eq!(sentence(&titles(&["A", "B", "C"])), "3 other sessions");
        assert_eq!(full_path(Path::new("/p"), "./x/../a.rs"), Path::new("/p/a.rs"));
        assert_eq!(full_path(Path::new("/p"), "/q/a.rs"), Path::new("/q/a.rs"));
    }
}
