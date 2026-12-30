//! What the switcher lists: recent sessions and every project, everything that matches what's
//! typed, or what's inside one project or ecosystem.

use std::cmp::Reverse;

use super::Workspace;
use super::sidebar::Place;
use crate::changes::CheckoutStatus;
use crate::store::{Project, ThreadMeta};
use crate::switcher::{Line, Note, Row, Target, score};

/// How many recent sessions lead the list before anything is typed.
const RECENT: usize = 7;
/// Past this, typing another letter is quicker than reading on.
const FOUND: usize = 60;

type Used = (Option<usize>, u64);

impl Workspace {
    /// The switcher's lines for what's typed (in words, lower case), inside `place` if it's in one.
    /// `commands` are found with the places once something is typed, after those that match as well.
    pub(crate) fn switcher_lines(
        &self,
        place: Option<&Place>,
        words: &[&str],
        commands: Vec<Row>,
        cx: &gpui_kit::App,
    ) -> Vec<Line> {
        let lines = match place {
            None if words.is_empty() => return self.start_lines(cx),
            None => self.all_lines(cx),
            Some(Place::Project(id)) => self.project_lines(id, cx),
            Some(Place::Ecosystem(id)) => self.ecosystem_lines(id, cx),
        };
        if words.is_empty() {
            return lines.into_iter().map(|(_, line)| line).collect();
        }
        let commands = commands.into_iter().map(|row| (Used::default(), Line::Row(row)));
        let mut found: Vec<(u32, Used, Row)> = lines
            .into_iter()
            .chain(commands)
            .filter_map(|(used, line)| match line {
                Line::Row(row) => Some((score(words, &row)?, used, row)),
                Line::Label(_) => None,
            })
            .collect();
        found.sort_by_key(|(score, used, _)| Reverse((*score, *used)));
        found.into_iter().take(FOUND).map(|(_, _, row)| Line::Row(row)).collect()
    }

    /// The sessions in these projects, the last used first, without the new threads nothing was
    /// said in.
    fn sessions_in<'a>(
        &'a self,
        projects: impl Iterator<Item = &'a Project>,
        cx: &gpui_kit::App,
    ) -> Vec<(Used, &'a Project, &'a ThreadMeta)> {
        let mut sessions: Vec<_> = projects
            .flat_map(|p| p.threads.iter().map(move |t| (p, t)))
            .filter(|(_, t)| !t.archived && !self.is_blank(t, cx))
            .map(|(p, t)| (self.last_used(t), p, t))
            .collect();
        sessions.sort_by_key(|(used, ..)| Reverse(*used));
        sessions
    }

    fn session_line(&self, project: &Project, thread: &ThreadMeta, cx: &gpui_kit::App) -> Row {
        let current = self.active.as_deref() == Some(thread.id.as_str());
        let note = match self.session_state(thread, cx) {
            _ if current => Note::Plain("current".into()),
            Some(state) => Note::Session(state),
            None => Note::Plain(crate::history::touched_label(thread.updated_at, &chrono::Local::now())),
        };
        Row {
            target: Target::Session(thread.id.clone()),
            title: thread.title.clone().unwrap_or_else(|| "New thread".into()),
            detail: self.session_place(project),
            note: Some(note),
            project: Some(self.listed_as(project).id.clone()),
            place: None,
        }
    }

    fn project_line(&self, project: &Project) -> Row {
        Row {
            target: Target::Project(project.id.clone()),
            title: project.name.clone(),
            detail: super::display_path(&project.path, &self.home),
            note: None,
            project: Some(project.id.clone()),
            place: Some(Place::Project(project.id.clone())),
        }
    }

    fn ecosystem_line(&self, id: &str, cx: &gpui_kit::App) -> Option<Row> {
        let ecosystem = self.ecosystems.read(cx).get(id)?;
        let count = ecosystem.members.len();
        Some(Row {
            target: Target::Ecosystem(id.into()),
            title: ecosystem.name.clone(),
            detail: format!("Ecosystem · {count} project{}", if count == 1 { "" } else { "s" }),
            note: None,
            project: None,
            place: Some(Place::Ecosystem(id.into())),
        })
    }

    /// Before anything is typed: the sessions last used, the one before this first, then every
    /// ecosystem and project.
    fn start_lines(&self, cx: &gpui_kit::App) -> Vec<Line> {
        let recent: Vec<Line> = self
            .sessions_in(self.state.projects.iter(), cx)
            .into_iter()
            .filter(|(_, _, t)| self.active.as_ref() != Some(&t.id))
            .take(RECENT)
            .map(|(_, p, t)| Line::Row(self.session_line(p, t, cx)))
            .collect();
        let mut lines = Vec::new();
        if !recent.is_empty() {
            lines.push(Line::Label("Recent"));
            lines.extend(recent);
        }
        lines.push(Line::Label("Projects"));
        lines.extend(self.project_rows(cx).into_iter().map(|(_, row)| Line::Row(row)));
        lines
    }

    /// Every project, those of an ecosystem after its own row.
    fn project_rows(&self, cx: &gpui_kit::App) -> Vec<(Used, Row)> {
        let mut rows = Vec::new();
        let mut above: Option<String> = None;
        for (project, trees) in self.sidebar_groups() {
            let used = trees.iter().filter_map(|t| self.checkout_used(&t.path)).max().unwrap_or_default();
            let ecosystem = self.group_ecosystem(&trees).map(str::to_string);
            if let Some(id) = ecosystem.as_deref().filter(|id| above.as_deref() != Some(*id)) {
                rows.extend(self.ecosystem_line(id, cx).map(|row| (used, row)));
            }
            above = ecosystem;
            rows.push((used, self.project_line(project)));
        }
        rows
    }

    /// Everything there is to go to, for searching.
    fn all_lines(&self, cx: &gpui_kit::App) -> Vec<(Used, Line)> {
        let sessions = self.sessions_in(self.state.projects.iter(), cx);
        let sessions = sessions.into_iter().map(|(used, p, t)| (used, Line::Row(self.session_line(p, t, cx))));
        let projects = self.project_rows(cx).into_iter().map(|(used, row)| (used, Line::Row(row)));
        let checkouts =
            self.sidebar_groups().into_iter().flat_map(|(project, trees)| self.checkout_rows(project, &trees));
        sessions.chain(projects).chain(checkouts).collect()
    }

    fn checkout_rows(&self, project: &Project, trees: &[super::Checkout]) -> Vec<(Used, Line)> {
        let active = self.active_project().map(|p| &p.path);
        trees
            .iter()
            .filter(|tree| tree.branch.is_some())
            .map(|tree| {
                let note = match tree.status {
                    _ if active == Some(&tree.path) => Some(Note::Plain("current".into())),
                    CheckoutStatus::Clean => None,
                    CheckoutStatus::Dirty => Some(Note::Uncommitted),
                    CheckoutStatus::Unpushed => Some(Note::Unpushed),
                };
                let row = Row {
                    target: Target::Checkout(tree.path.clone()),
                    title: tree.branch.clone().unwrap_or_default(),
                    detail: format!("{} · {}", project.name, super::display_path(&tree.path, &self.home)),
                    note,
                    project: Some(project.id.clone()),
                    place: None,
                };
                (self.checkout_used(&tree.path).unwrap_or_default(), Line::Row(row))
            })
            .collect()
    }

    fn project_lines(&self, id: &str, cx: &gpui_kit::App) -> Vec<(Used, Line)> {
        let Some((project, trees)) = self.checkouts_of(id) else { return Vec::new() };
        let action = |target: Target, title: &str, detail: &str| {
            let row = Row {
                target,
                title: title.into(),
                detail: detail.into(),
                note: None,
                project: Some(project.id.clone()),
                place: None,
            };
            (Used::default(), Line::Row(row))
        };
        let mut lines = vec![action(Target::NewThread(project.id.clone()), "New thread", "")];
        let checkouts = self.checkout_rows(project, &trees);
        if !checkouts.is_empty() {
            let target = Target::NewWorktree(project.id.clone());
            lines.push(action(target, "New thread in a new worktree…", ""));
            lines.push((Used::default(), Line::Label("Branches and worktrees")));
            lines.extend(checkouts);
        }
        let inside = self.state.projects.iter().filter(|p| trees.iter().any(|t| t.path == p.path));
        lines.extend(self.labelled_sessions(inside, cx));
        lines
    }

    fn ecosystem_lines(&self, id: &str, cx: &gpui_kit::App) -> Vec<(Used, Line)> {
        let page = Row {
            target: Target::EcosystemPage(id.into()),
            title: "Ecosystem page".into(),
            detail: "Change sets and pull requests across its repositories".into(),
            note: None,
            project: None,
            place: None,
        };
        let mut lines = vec![(Used::default(), Line::Row(page)), (Used::default(), Line::Label("Projects"))];
        let groups: Vec<_> =
            self.sidebar_groups().into_iter().filter(|(_, trees)| self.group_ecosystem(trees) == Some(id)).collect();
        for (project, trees) in &groups {
            let used = trees.iter().filter_map(|t| self.checkout_used(&t.path)).max().unwrap_or_default();
            lines.push((used, Line::Row(self.project_line(project))));
        }
        let trees: Vec<_> = groups.iter().flat_map(|(_, trees)| trees).collect();
        let inside = self.state.projects.iter().filter(|p| trees.iter().any(|t| t.path == p.path));
        lines.extend(self.labelled_sessions(inside, cx));
        lines
    }

    fn labelled_sessions<'a>(
        &'a self,
        projects: impl Iterator<Item = &'a Project>,
        cx: &gpui_kit::App,
    ) -> Vec<(Used, Line)> {
        let sessions = self.sessions_in(projects, cx);
        let label = (!sessions.is_empty()).then_some((Used::default(), Line::Label("Sessions")));
        let rows = sessions.into_iter().map(|(used, p, t)| (used, Line::Row(self.session_line(p, t, cx))));
        label.into_iter().chain(rows).collect()
    }
}
