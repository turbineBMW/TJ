//! Opening the search dialog (`search_view.rs`) over every thread, and a result picked in it.

use std::sync::Arc;

use super::*;
use crate::search::Source;

impl Workspace {
    pub(super) fn open_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_hover_overlay(cx);
        let (workspace, sources) = (cx.entity().downgrade(), self.search_sources());
        let view = cx.new(|cx| crate::search_view::SearchView::new(workspace, sources, window, cx));
        let shown = view.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            // Enter is the view's, as in the switcher.
            dialog.w(px(820.)).margin_top(px(90.)).close_button(false).on_ok(|_, _, _| false).child(shown.clone())
        });
        view.update(cx, |v, cx| v.focus(window, cx));
    }

    /// Every thread, archived ones too. A worktree's threads count as its repository's, as in
    /// the sidebar.
    fn search_sources(&self) -> Vec<Arc<Source>> {
        let active = self.active_project().map(|p| p.path.clone());
        let groups = self.sidebar_groups();
        let mut sources = Vec::new();
        for project in &self.state.projects {
            let group = groups.iter().find(|(_, trees)| trees.iter().any(|t| t.path == project.path));
            let here = active.as_ref().is_some_and(|active| {
                *active == project.path || group.is_some_and(|(_, trees)| trees.iter().any(|tree| tree.path == *active))
            });
            let name = group.map_or(&project.name, |(header, _)| &header.name);
            sources.extend(project.threads.iter().map(|thread| {
                Arc::new(Source {
                    thread: thread.id.clone(),
                    transcript: self.paths.transcript(&thread.id),
                    project: name.clone(),
                    title: thread.title.clone().unwrap_or_else(|| "New thread".into()),
                    archived: thread.archived,
                    updated_at: thread.updated_at,
                    here,
                })
            }));
        }
        sources
    }

    /// Open a thread at the `message`th thing said in it, with what `text` finds there marked.
    pub(crate) fn open_found(
        &mut self,
        thread_id: &str,
        text: &str,
        message: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_thread(thread_id, window, cx);
        if let Some(thread) = self.threads.get(thread_id).cloned() {
            thread.update(cx, |t, cx| t.show_found(text, message, window, cx));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::open_quiet;
    use super::Workspace;
    use crate::search::tests::{prompt, reply, tool, write};
    use crate::store::{Paths, new_id};
    use gpui_kit::component::WindowExt as _;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{Entity, TestAppContext, VisualTestContext};

    fn settle(cx: &mut VisualTestContext) {
        for _ in 0..5 {
            cx.background_executor.advance_clock(std::time::Duration::from_millis(200));
            cx.run_until_parked();
            cx.update(|window, cx| window.render_frame(cx));
        }
    }

    /// A thread titled `title` in the project, with a conversation about `word`.
    fn thread(
        workspace: &Entity<Workspace>,
        paths: &Paths,
        project: &str,
        title: &str,
        word: &str,
        cx: &mut VisualTestContext,
    ) -> String {
        let id = workspace.update(cx, |w, _| {
            let id = w.state.new_thread(project).unwrap();
            w.state.thread_mut(&id).unwrap().title = Some(title.into());
            id
        });
        let mut records = vec![prompt("Where does it go?")];
        records.extend(tool("t", "Bash", word));
        let (first, rest) = word.split_at(word.len() / 2);
        records.extend(reply(&["We decided on the ", first, rest, "."]));
        write(&paths.transcript(&id), &records);
        id
    }

    #[gpui_kit::test]
    fn searching_opens_an_archived_thread_of_another_project_on_the_match(cx: &mut TestAppContext) {
        let (window, workspace, paths, root) = open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let other = root.parent().unwrap().join(format!("other-{}", new_id()));
        std::fs::create_dir_all(&other).unwrap();
        let (here, there) = workspace.update(cx, |w, _| {
            let there = w.state.add_project(&other).id.clone();
            (w.active_project_id().unwrap(), there)
        });
        let near = thread(&workspace, &paths, &here, "Near", "summary table", cx);
        let far = thread(&workspace, &paths, &there, "Far", "summary cache", cx);
        workspace.update(cx, |w, _| w.state.thread_mut(&far).unwrap().archived = true);
        cx.update(|window, cx| window.render_frame(cx));

        // Only the project on show: the archived thread of the other one isn't found.
        cx.simulate_keystrokes("ctrl-shift-f");
        settle(cx);
        cx.simulate_input("\"summary cache\"");
        cx.simulate_keystrokes("alt-p");
        settle(cx);
        cx.simulate_keystrokes("enter");
        settle(cx);
        assert!(cx.update(|window, cx| window.has_active_dialog(cx)), "nothing to open");

        // All projects again; Enter before the results are in opens the first when they are.
        cx.simulate_keystrokes("alt-p enter");
        settle(cx);
        assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));
        assert_eq!(workspace.read_with(cx, |w, _| w.active.clone()), Some(far.clone()));
        let view = workspace.read_with(cx, |w, _| w.threads[&far].clone());
        assert_eq!(view.read_with(cx, |t, _| t.found_text()), Some("summary cache".into()));

        // The caret is in the find bar, and Escape hands it back to the prompt box.
        cx.simulate_keystrokes("escape");
        settle(cx);
        assert_eq!(view.read_with(cx, |t, _| t.found_text()), None);
        assert!(cx.update(|window, cx| view.read(cx).prompt_focus(cx).is_focused(window)));

        // A query typed over another: only the later one's results are listed.
        cx.simulate_keystrokes("ctrl-shift-f");
        cx.simulate_input("cache");
        cx.simulate_keystrokes("backspace backspace backspace backspace backspace");
        cx.simulate_input("summary table");
        cx.simulate_keystrokes("enter");
        settle(cx);
        assert_eq!(workspace.read_with(cx, |w, _| w.active.clone()), Some(near));
    }

    #[gpui_kit::test]
    fn up_and_down_pick_a_result_and_a_click_opens_one(cx: &mut TestAppContext) {
        let (window, workspace, paths, _) = open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let project = workspace.read_with(cx, |w, _| w.active_project_id().unwrap());
        let ids: Vec<String> =
            ["A", "B", "C"].map(|t| thread(&workspace, &paths, &project, t, "summary cache", cx)).into();
        workspace.update(cx, |w, _| {
            for (at, id) in ids.iter().enumerate() {
                w.state.thread_mut(id).unwrap().updated_at = 100 - at as u64;
            }
        });
        let active = |cx: &mut VisualTestContext| workspace.read_with(cx, |w, _| w.active.clone().unwrap());
        cx.update(|window, cx| window.render_frame(cx));
        for (keys, id) in [("down down enter", &ids[2]), ("up up enter", &ids[1]), ("down down down enter", &ids[0])] {
            cx.simulate_keystrokes("ctrl-shift-f");
            cx.simulate_input("cache");
            settle(cx);
            cx.simulate_keystrokes(keys);
            settle(cx);
            assert_eq!(&active(cx), id, "{keys}");
        }
        cx.simulate_keystrokes("ctrl-shift-f");
        cx.simulate_input("cache");
        settle(cx);
        cx.update(|window, cx| window.click(("search-hit", 1usize), cx));
        settle(cx);
        assert_eq!(active(cx), ids[1]);
    }
}
