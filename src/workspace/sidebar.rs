//! What the sidebar folds away, and the keys that move through what's left.
//!
//! An ecosystem folds to one line while the project on show isn't one of its own, unless it's kept
//! open; the line says what its sessions are up to. A project lists its main checkout, the one on
//! show, those with a session working or wanting the user, and the few used last; its other
//! worktrees fold behind "N more".
//!
//! Next and previous project move by the sidebar's outermost entries, so an ecosystem counts as
//! one. Next and previous checkout move by the rows listed within one.

use std::cmp::Reverse;
use std::path::Path;

use gpui_kit::{
    assets::IconName,
    base::h_flex,
    component::{ActiveTheme as _, Icon, Sizable as _, WindowExt as _, tooltip::Tooltip},
    prelude::FluentBuilder as _,
    *,
};

use super::{Checkout, RenameTarget, Workspace};
use crate::attention::AttentionKind;
use crate::changes::CheckoutStatus;
use crate::store::{Project, ThreadMeta};
use crate::thread::Status;

type Group<'a> = (&'a Project, Vec<Checkout>);

/// How many idle worktrees stay listed, the ones used last.
const RECENT_CHECKOUTS: usize = 2;

impl Workspace {
    // ---------- ecosystems ----------

    /// Whether an ecosystem shows as one line.
    pub(super) fn ecosystem_folded(&self, id: &str) -> bool {
        if self.state.open_ecosystems.contains(id) {
            return false;
        }
        self.folded_here.as_deref() == Some(id) || !self.shows_ecosystem(id)
    }

    /// Whether the project on show is one of the ecosystem's.
    fn shows_ecosystem(&self, id: &str) -> bool {
        self.active_project().is_some_and(|p| self.ecosystem_for(&p.id).as_deref() == Some(id))
    }

    /// Fold or open an ecosystem by hand. One opened this way stays open until it's folded again;
    /// one folded with its project on show opens on the next move.
    pub(super) fn fold_ecosystem(&mut self, id: &str, fold: bool, cx: &mut Context<Self>) {
        let here = self.shows_ecosystem(id);
        if fold {
            self.state.open_ecosystems.remove(id);
            self.folded_here = here.then(|| id.to_string());
        } else {
            self.folded_here = None;
            // The project on show opens it already.
            if !here {
                self.state.open_ecosystems.insert(id.to_string());
            }
        }
        self.save();
        cx.notify();
    }

    pub(super) fn keep_ecosystem_open(&mut self, id: &str, keep: bool, cx: &mut Context<Self>) {
        if keep {
            self.state.open_ecosystems.insert(id.to_string());
            self.folded_here = None;
        } else {
            self.state.open_ecosystems.remove(id);
        }
        self.save();
        cx.notify();
    }

    /// The end of a folded ecosystem's line: how many of its sessions want the user, stopped,
    /// finished or are working, or else how many projects it has.
    pub(super) fn folded_summary(&self, id: &str, groups: &[Group], cx: &App) -> AnyElement {
        let inside: Vec<_> = groups.iter().filter(|(_, trees)| self.group_ecosystem(trees) == Some(id)).collect();
        let (mut waiting, mut stopped, mut finished, mut working) = (0, 0, 0, 0);
        for thread in inside.iter().flat_map(|(_, trees)| trees).flat_map(|tree| self.sessions_at(&tree.path)) {
            match (thread.unseen.as_ref().map(|a| a.kind), self.session_status(thread, cx)) {
                (Some(AttentionKind::Stopped), _) => stopped += 1,
                (Some(AttentionKind::Finished), _) => finished += 1,
                (Some(_), _) | (None, Status::AwaitingApproval) => waiting += 1,
                (None, Status::Running) => working += 1,
                (None, Status::Idle) => {}
            }
        }
        let theme = cx.theme();
        let counts: Vec<_> = [
            (waiting, IconName::CircleQuestionMark, theme.warning, "waiting for you"),
            (stopped, IconName::CircleAlert, theme.danger, "stopped on a problem"),
            (finished, IconName::CircleCheck, theme.success, "finished, not looked at yet"),
            (working, IconName::Bot, theme.primary, "working"),
        ]
        .into_iter()
        .filter(|(count, ..)| *count > 0)
        .collect();
        if counts.is_empty() {
            let projects = if inside.len() == 1 { "project" } else { "projects" };
            let text = format!("{} {projects}", inside.len());
            return div().flex_none().text_xs().opacity(0.7).child(text).into_any_element();
        }
        let tip = counts.iter().map(|(n, _, _, what)| format!("{n} {what}")).collect::<Vec<_>>().join("\n");
        h_flex()
            .id(SharedString::from(format!("ecosystem-summary-{id}")))
            .flex_none()
            .gap_2()
            .text_xs()
            .children(counts.into_iter().map(|(count, icon, color, _)| {
                h_flex().gap_1().text_color(color).child(Icon::new(icon).xsmall()).child(count.to_string())
            }))
            .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
            .into_any_element()
    }

    // ---------- worktrees ----------

    fn project_at(&self, path: &Path) -> Option<&Project> {
        self.state.projects.iter().find(|p| p.path == path)
    }

    fn sessions_at(&self, path: &Path) -> impl Iterator<Item = &ThreadMeta> {
        self.project_at(path).into_iter().flat_map(|p| &p.threads).filter(|t| !t.archived)
    }

    fn session_status(&self, thread: &ThreadMeta, cx: &App) -> Status {
        self.threads.get(&thread.id).map_or(Status::Idle, |t| t.read(cx).status)
    }

    /// When a checkout was last used, to compare with others': by the visits since TJ started,
    /// then by its sessions. `None` if it never was.
    fn last_used(&self, path: &Path) -> Option<(Option<usize>, u64)> {
        let visit = self.visited_checkouts.iter().position(|p| p == path);
        let session = self.sessions_at(path).map(|t| t.updated_at).max();
        (visit.is_some() || session.is_some()).then(|| (visit, session.unwrap_or(0)))
    }

    /// The worktrees of a project that fold away. A lone one doesn't: the line saying so would
    /// take its place.
    fn idle_checkouts<'t>(&self, trees: &'t [Checkout], cx: &App) -> Vec<&'t Checkout> {
        let renaming = |t: &ThreadMeta| matches!(&self.renaming, Some((RenameTarget::Thread(id), _)) if *id == t.id);
        let mut idle: Vec<&Checkout> = trees
            .iter()
            .skip(1)
            .filter(|tree| {
                !self
                    .sessions_at(&tree.path)
                    .any(|t| t.unseen.is_some() || self.session_status(t, cx) != Status::Idle || renaming(t))
            })
            .collect();
        let mut used: Vec<_> = idle.iter().filter_map(|t| Some((self.last_used(&t.path)?, &t.path))).collect();
        used.sort_by_key(|(at, _)| Reverse(*at));
        let recent: Vec<_> = used.into_iter().take(RECENT_CHECKOUTS).map(|(_, path)| path).collect();
        let active = self.active_project().map(|p| &p.path);
        idle.retain(|tree| active != Some(&tree.path) && !recent.contains(&&tree.path));
        if idle.len() < 2 { Vec::new() } else { idle }
    }

    /// The rows of a project: its checkouts, less those folded away.
    pub(super) fn visible_checkouts<'t>(
        &self,
        project: &Project,
        trees: &'t [Checkout],
        cx: &App,
    ) -> Vec<&'t Checkout> {
        if self.unfolded_worktrees.contains(&project.id) {
            return trees.iter().collect();
        }
        let idle = self.idle_checkouts(trees, cx);
        trees.iter().filter(|tree| !idle.iter().any(|i| i.path == tree.path)).collect()
    }

    /// The line that lists a project's idle worktrees, or folds them again.
    pub(super) fn idle_checkouts_row(
        &self,
        project: &Project,
        trees: &[Checkout],
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let idle = self.idle_checkouts(trees, cx);
        if idle.is_empty() {
            return None;
        }
        let unfolded = self.unfolded_worktrees.contains(&project.id);
        let theme = cx.theme();
        let (muted, hover) = (theme.sidebar_foreground.opacity(0.6), theme.sidebar_foreground.opacity(0.06));
        let count = |status| idle.iter().filter(|t| t.status == status).count();
        let (dirty, unpushed) = (count(CheckoutStatus::Dirty), count(CheckoutStatus::Unpushed));
        // Work left in a worktree that isn't listed.
        let left = match (dirty, unpushed) {
            _ if unfolded => None,
            (0, 0) => None,
            (0, n) => Some((format!("{n} unpushed"), theme.warning)),
            (n, _) => Some((format!("{n} uncommitted"), theme.danger)),
        };
        let label = if unfolded { "Show fewer".to_string() } else { format!("{} more worktrees", idle.len()) };
        let id = project.id.clone();
        let row = h_flex()
            .id(SharedString::from(format!("idle-checkouts-{id}")))
            .test_support()
            .mx_2()
            .px_2()
            .py_1()
            .gap_2()
            .rounded_md()
            .cursor_pointer()
            .text_xs()
            .text_color(muted)
            .hover(|el| el.bg(hover))
            .child(Icon::new(if unfolded { IconName::ChevronUp } else { IconName::ChevronRight }).xsmall())
            .child(div().flex_1().min_w_0().truncate().child(label))
            .when_some(left, |el, (text, color)| el.child(div().flex_none().text_color(color).child(text)))
            .on_click(cx.listener(move |this, _, _, cx| {
                if !this.unfolded_worktrees.remove(&id) {
                    this.unfolded_worktrees.insert(id.clone());
                }
                cx.notify();
            }));
        Some(row.into_any_element())
    }

    // ---------- keys ----------

    /// The sidebar's outermost entries: an ecosystem's projects together, any other on its own.
    fn sidebar_items(&self) -> Vec<Vec<Group<'_>>> {
        let mut items: Vec<(Option<String>, Vec<Group>)> = Vec::new();
        for group in self.sidebar_groups() {
            let ecosystem = self.group_ecosystem(&group.1).map(str::to_string);
            match items.last_mut() {
                Some((above, groups)) if ecosystem.is_some() && *above == ecosystem => groups.push(group),
                _ => items.push((ecosystem, vec![group])),
            }
        }
        items.into_iter().map(|(_, groups)| groups).collect()
    }

    /// Move by outermost entry, returning to the checkout last used in it.
    pub(super) fn step_project(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        let items = self.sidebar_items();
        if items.is_empty() {
            return;
        }
        let current = self.active_project().and_then(|p| {
            items.iter().position(|groups| groups.iter().any(|(_, trees)| trees.iter().any(|t| t.path == p.path)))
        });
        let next = current.map_or(0, |i| (i as isize + step).rem_euclid(items.len() as isize) as usize);
        if current == Some(next) {
            return;
        }
        let id = items[next]
            .iter()
            .flat_map(|(_, trees)| trees)
            .filter_map(|tree| Some((self.last_used(&tree.path)?, self.project_at(&tree.path)?)))
            .max_by_key(|(at, _)| *at)
            .map_or(items[next][0].0, |(_, project)| project)
            .id
            .clone();
        self.open_project(&id, window, cx);
    }

    /// Move by checkout row within the entry on show. A running session's row counts as its
    /// checkout's.
    pub(super) fn step_checkout(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(active) = self.active_project().map(|p| p.path.clone()) else { return };
        let next = self.sidebar_items().iter().find_map(|groups| {
            let rows: Vec<&Checkout> =
                groups.iter().flat_map(|(project, trees)| self.visible_checkouts(project, trees, cx)).collect();
            let i = rows.iter().position(|tree| tree.path == active)?;
            Some(rows[(i as isize + step).rem_euclid(rows.len() as isize) as usize].path.clone())
        });
        if let Some(path) = next.filter(|path| *path != active) {
            self.open_checkout(&path, window, cx);
        }
    }

    /// The next session that wants the user, down the sidebar from the one on show: first those
    /// asking something not looked at yet, then those that finished or stopped since, then those
    /// looked at but still waiting for an answer.
    fn next_waiting(&self, cx: &App) -> Option<String> {
        let groups = self.sidebar_groups();
        let threads: Vec<&ThreadMeta> =
            groups.iter().flat_map(|(_, trees)| trees).flat_map(|tree| self.sessions_at(&tree.path)).collect();
        let after = threads.iter().position(|t| self.active.as_ref() == Some(&t.id)).map_or(0, |i| i + 1);
        let (before, rest) = threads.split_at(after);
        rest.iter()
            .chain(before)
            .filter(|t| self.active.as_ref() != Some(&t.id))
            .filter_map(|t| {
                let rank = match t.unseen.as_ref().map(|a| a.kind) {
                    Some(kind) if kind.is_waiting() => 0,
                    Some(_) => 1,
                    None if self.session_status(t, cx) == Status::AwaitingApproval => 2,
                    None => return None,
                };
                Some((rank, &t.id))
            })
            // The first of the lowest.
            .min_by_key(|(rank, _)| *rank)
            .map(|(_, id)| id.clone())
    }

    pub(super) fn open_next_waiting(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(thread) = self.next_waiting(cx) else {
            window.push_notification("No other session needs you.", cx);
            return;
        };
        self.open_thread(&thread, window, cx);
        if let Some(project) = self.active_project_id() {
            self.scroll_to_project(&project);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{Checkout, Project, Workspace};
    use crate::attention::{Attention, AttentionKind};
    use crate::changes::CheckoutStatus;
    use crate::ecosystem::Member;
    use crate::store::State;
    use crate::workspace::tests::open_quiet;
    use gpui_kit::{Entity, SharedString, TestAppContext, VisualTestContext, test::TestWindowExt as _};

    /// The demo project and `ios` in an ecosystem, with `alone` and `last` after it.
    fn open_group(cx: &mut TestAppContext) -> (VisualTestContext, Entity<Workspace>, crate::store::Paths, String) {
        let (window, workspace, paths, root) = open_quiet(cx);
        let mut cx = VisualTestContext::from_window(window, cx);
        let id = workspace.update_in(&mut cx, |w, _, cx| {
            // Keep the checkouts as the tests set them.
            w.dirty_checking = true;
            for name in ["ios", "alone", "last"] {
                let path = root.parent().unwrap().join(name);
                std::fs::create_dir_all(&path).unwrap();
                w.state.add_project(&path);
            }
            let members = ["demo-project", "ios"]
                .map(|name| Member { project: project(w, name).id.clone(), role: String::new() })
                .to_vec();
            let id = w.ecosystems.update(cx, |s, cx| s.save(None, "Demo", members, cx)).unwrap();
            w.sync_ecosystems(cx);
            id
        });
        cx.run_until_parked();
        (cx, workspace, paths, id)
    }

    fn project<'a>(w: &'a Workspace, name: &str) -> &'a Project {
        w.state.projects.iter().find(|p| p.name == name).unwrap()
    }

    fn shown(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> String {
        workspace.read_with(cx, |w, _| w.active_project().unwrap().name.clone())
    }

    fn press(keys: &str, cx: &mut VisualTestContext) {
        cx.simulate_keystrokes(keys);
        cx.update(|window, cx| window.render_frame(cx));
    }

    fn listed(id: &str, cx: &mut VisualTestContext) -> bool {
        let id = SharedString::from(id.to_string());
        cx.update(|window, cx| {
            window.render_frame(cx);
            window.try_find(id).is_some()
        })
    }

    #[gpui_kit::test]
    fn project_keys_take_an_ecosystem_as_one_and_checkout_keys_move_inside_it(cx: &mut TestAppContext) {
        let (mut cx, workspace, ..) = open_group(cx);
        let cx = &mut cx;
        cx.update(|window, cx| window.render_frame(cx));
        for (key, expected) in [
            ("ctrl-alt-j", "ios"),
            ("ctrl-alt-j", "demo-project"),
            ("ctrl-alt-k", "ios"),
            ("ctrl-alt-n", "alone"),
            // A project on its own has nowhere else to go.
            ("ctrl-alt-j", "alone"),
            ("ctrl-alt-n", "last"),
            // Back in the ecosystem where it was left.
            ("ctrl-alt-n", "ios"),
            ("ctrl-alt-p", "last"),
        ] {
            press(key, cx);
            assert_eq!(shown(&workspace, cx), expected, "{key}");
        }
    }

    #[gpui_kit::test]
    fn an_ecosystem_folds_when_left_unless_kept_open(cx: &mut TestAppContext) {
        let (mut cx, workspace, paths, id) = open_group(cx);
        let cx = &mut cx;
        let ios = workspace.read_with(cx, |w, _| format!("project-{}", project(w, "ios").id));
        let chevron = SharedString::from(format!("fold-ecosystem-{id}"));
        let click = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                window.render_frame(cx);
                window.click(chevron.clone(), cx);
                window.render_frame(cx);
            })
        };
        assert!(listed(&ios, cx), "open while one of its projects is on show");
        click(cx);
        assert!(!listed(&ios, cx), "folded by hand");
        assert_eq!(shown(&workspace, cx), "demo-project", "the chevron doesn't open the page");
        press("ctrl-alt-j", cx);
        assert_eq!(shown(&workspace, cx), "ios");
        assert!(listed(&ios, cx), "moving inside opens it");

        press("ctrl-alt-n", cx);
        assert!(!listed(&ios, cx), "folded once left");
        assert!(listed(&format!("ecosystem-{id}"), cx), "its line stays");
        click(cx);
        assert!(listed(&ios, cx), "opened by hand");
        press("ctrl-alt-n", cx);
        assert!(listed(&ios, cx), "and it stays open");
        assert!(State::load(&paths).unwrap().open_ecosystems.contains(&id));
        click(cx);
        assert!(!listed(&ios, cx));
        assert!(State::load(&paths).unwrap().open_ecosystems.is_empty());
    }

    #[gpui_kit::test]
    fn idle_worktrees_fold_and_the_keys_skip_them(cx: &mut TestAppContext) {
        let (mut cx, workspace, ..) = open_group(cx);
        let cx = &mut cx;
        let (alone, id) = workspace.update_in(cx, |w, window, cx| {
            let (path, id) = (project(w, "alone").path.clone(), project(w, "alone").id.clone());
            let tree = |path: &Path, status| Checkout { path: path.to_owned(), branch: Some("topic".into()), status };
            let mut trees = vec![tree(&path, CheckoutStatus::Clean)];
            for name in ["a", "b", "c", "d", "e"] {
                let folder = path.with_file_name(name);
                std::fs::create_dir_all(&folder).unwrap();
                trees.push(tree(&folder, CheckoutStatus::Dirty));
            }
            w.checkouts.insert(path.clone(), trees);
            // Two used before, and one that wants the user.
            for (name, at) in [("b", 10), ("d", 20), ("e", 5)] {
                let project = w.state.add_project(&path.with_file_name(name)).id.clone();
                let thread = w.state.new_thread(&project).unwrap();
                let meta = w.state.thread_mut(&thread).unwrap();
                meta.updated_at = at;
                if name == "e" {
                    meta.unseen = Some(Attention { kind: AttentionKind::Question, detail: String::new(), at });
                }
            }
            w.open_project(&id, window, cx);
            (path, id)
        });
        let rows = |cx: &mut VisualTestContext| {
            workspace.read_with(cx, |w, cx| {
                let trees = &w.checkouts[&alone];
                let rows = w.visible_checkouts(project(w, "alone"), trees, cx);
                rows.iter().map(|t| t.path.file_name().unwrap().to_string_lossy().into_owned()).collect::<Vec<_>>()
            })
        };
        assert_eq!(rows(cx), ["alone", "b", "d", "e"], "the last two used, and the one waiting");
        let more = format!("idle-checkouts-{id}");
        assert!(listed(&more, cx));
        press("ctrl-alt-j", cx);
        assert_eq!(shown(&workspace, cx), "b");
        assert_eq!(rows(cx), ["alone", "b", "d", "e"], "looking at a listed one hides none");
        press("ctrl-alt-j", cx);
        assert_eq!(shown(&workspace, cx), "d", "past the folded c");

        cx.update(|window, cx| {
            window.click(SharedString::from(more.clone()), cx);
            window.render_frame(cx);
        });
        assert_eq!(rows(cx).len(), 6);
        press("ctrl-alt-k", cx);
        assert_eq!(shown(&workspace, cx), "c", "the keys follow what's listed");
        assert!(listed(&more, cx), "and it can fold again");
    }

    #[gpui_kit::test]
    fn the_waiting_key_goes_to_questions_first_then_to_what_finished(cx: &mut TestAppContext) {
        let (mut cx, workspace, ..) = open_group(cx);
        let cx = &mut cx;
        cx.update(|window, cx| window.render_frame(cx));
        let first = workspace.read_with(cx, |w, _| w.active.clone());
        press("ctrl-alt-i", cx);
        assert_eq!(workspace.read_with(cx, |w, _| w.active.clone()), first, "nothing to go to");
        workspace.update(cx, |w, _| {
            for (name, kind) in [("ios", AttentionKind::Finished), ("last", AttentionKind::Question)] {
                let project = project(w, name).id.clone();
                let thread = w.state.new_thread(&project).unwrap();
                w.state.thread_mut(&thread).unwrap().unseen = Some(Attention { kind, detail: String::new(), at: 1 });
            }
        });
        press("ctrl-alt-i", cx);
        assert_eq!(shown(&workspace, cx), "last");
        press("ctrl-alt-i", cx);
        assert_eq!(shown(&workspace, cx), "ios");
        press("ctrl-alt-i", cx);
        assert_eq!(shown(&workspace, cx), "ios", "both have been looked at");
    }
}
